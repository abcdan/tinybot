use super::{feedback::Feedback, turn};
use crate::{
    App, audit,
    channel::ChannelAdapter,
    store::{self, Task},
};
use serde_json::json;
#[cfg(test)]
use std::sync::Arc;
use std::time::Duration;

async fn work_task(app: &App, task: &Task, feedback: Option<&Feedback>) -> anyhow::Result<()> {
    if let Some(preview) = crate::schedules::preview_context(&app.db, task).await? {
        return super::preview::run(app, task, preview).await;
    }
    turn::work_task(app, task, feedback).await
}

const TASK_WORKERS: usize = 6;
const PROGRESS_WORKERS: usize = 2;

pub fn register_workers(ticks: &mut laravel::task::Ticks) {
    use laravel::{container::Inject, foundation::Host, time::ToSpan};
    for lane in 0..TASK_WORKERS {
        ticks
            .every(
                1.millisecond(),
                |app: Inject<App>, channel: Inject<dyn ChannelAdapter>| async move {
                    work_next(&app, &*channel).await;
                },
            )
            .name(format!("chief:{lane}"))
            .immediately()
            .when(Host::is_server);
    }
    for lane in 0..PROGRESS_WORKERS {
        ticks
            .every(300.milliseconds(), |app: Inject<App>| async move {
                acknowledge_next(&app).await
            })
            .name(format!("progress:{lane}"))
            .immediately()
            .when(Host::is_server);
    }
    ticks
        .every(12.seconds(), |app: Inject<App>| async move {
            store::expire(&app.db).await?;
            app.forms.prune(&app.db).await?;
            Ok(())
        })
        .name("tasks:expire")
        .immediately()
        .when(Host::is_server);
}

async fn work_next(app: &App, channel: &dyn ChannelAdapter) {
    match store::claim(&app.db).await {
        Ok(Some(task)) => {
            run_task(app, &task, channel).await;
            return;
        }
        Ok(None) => {}
        Err(_) => tracing::warn!("unable to claim task"),
    }
    let _ = tokio::time::timeout(Duration::from_millis(550), app.task_ready.notified()).await;
}

#[cfg(test)]
pub async fn run(app: Arc<App>, channel: Arc<dyn ChannelAdapter>) {
    tokio::join!(
        futures::future::join_all((0..TASK_WORKERS).map(|_| async {
            loop {
                work_next(&app, &*channel).await;
            }
        })),
        futures::future::join_all((0..PROGRESS_WORKERS).map(|_| async {
            loop {
                acknowledge_next(&app).await;
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }))
    );
}

async fn run_task(app: &App, task: &Task, channel: &dyn ChannelAdapter) {
    let trace = start_audit(app, task).await;
    let group = store::groups::is_group_task(&app.db, &task.id)
        .await
        .unwrap_or(true);
    let result = audit::scope(trace.clone(), async {
        if group {
            return work_task(app, task, None).await;
        }
        let feedback = Feedback::default();
        let processing = work_task(app, task, Some(&feedback));
        tokio::pin!(processing);
        tokio::select! {
            biased;
            result = &mut processing => result,
            () = feedback.show(&app.db, task, channel) => processing.await,
        }
    })
    .await;
    if let Err(error) = &result {
        record_failure(app, task, trace.clone(), group, error).await;
    }
    app.delivery_ready.notify_one();
    finish_audit(trace, task, result.is_err()).await;
}

async fn acknowledge_next(app: &App) {
    let ready = match store::acknowledgements::claim(&app.db).await {
        Ok(Some(ready)) => ready,
        Ok(None) => return,
        Err(_) => {
            tracing::debug!("progress work could not be claimed");
            return;
        }
    };
    let trace = audit::Trace::for_progress(&app.db, &ready.task, &ready.user, ready.revision)
        .await
        .ok()
        .flatten();
    let progress = match (&trace, ready.queued) {
        (Some(trace), false) => trace.confirmed_progress().await.unwrap_or_default(),
        _ => Default::default(),
    };
    let confirmed_steps = progress.completed_steps;
    if ready.followup && confirmed_steps == 0 {
        if store::acknowledgements::retry_for_evidence(&app.db, &ready)
            .await
            .unwrap_or(false)
        {
            return;
        }
    }
    let reply = if !ready.followup || confirmed_steps > 0 {
        audit::scope(
            trace,
            super::acknowledgement::generate(
                app,
                &ready.user,
                &ready.request,
                ready.queued,
                &progress,
            ),
        )
        .await
        .ok()
        .flatten()
    } else {
        None
    };
    if store::acknowledgements::finish(&app.db, &ready, reply.as_deref(), confirmed_steps == 0)
        .await
        .is_err()
    {
        tracing::debug!("progress update could not enter delivery");
    } else if reply.is_some() {
        app.delivery_ready.notify_one();
    }
}

async fn record_failure(
    app: &App,
    task: &Task,
    trace: Option<audit::Trace>,
    group: bool,
    error: &anyhow::Error,
) {
    let failure = super::failure::classify(error);
    tracing::warn!(task=%task.id,category=failure.category,"task paused");
    audit::scope(
        trace,
        audit::record(
            "session",
            "failure",
            "blocked",
            serde_json::json!({"category":failure.category}),
        ),
    )
    .await;
    let explanation = if group {
        super::group::STOPPED.to_owned()
    } else {
        super::failure::explain(&app.db, task, &failure)
            .await
            .unwrap_or_else(|_| failure.message.into())
    };
    let recorded = if group {
        store::settle(&app.db, task, "blocked", Some(&explanation)).await
    } else {
        store::task_failures::record(&app.db, task, &explanation, failure.retryable).await
    };
    if recorded.is_err() {
        tracing::warn!(task=%task.id,"could not save task failure");
    }
}

#[cfg(test)]
pub(crate) async fn work(app: &App, task: &Task) -> anyhow::Result<()> {
    let trace = start_audit(app, task).await;
    let result = audit::scope(trace.clone(), work_task(app, task, None)).await;
    if let Err(error) = &result {
        let group = store::groups::is_group_task(&app.db, &task.id).await?;
        record_failure(app, task, trace.clone(), group, error).await;
    }
    finish_audit(trace, task, result.is_err()).await;
    result
}

async fn start_audit(app: &App, task: &Task) -> Option<audit::Trace> {
    match audit::Trace::start(&app.db, task).await {
        Ok(trace) => {
            audit::scope(
                trace.clone(),
                audit::record(
                    "session",
                    "agent",
                    "running",
                    json!({"revision":task.revision}),
                ),
            )
            .await;
            trace
        }
        Err(_) => {
            tracing::warn!("unable to start agent audit session");
            None
        }
    }
}

async fn finish_audit(trace: Option<audit::Trace>, task: &Task, failed: bool) {
    if let Some(trace) = trace
        && trace.finish(task, failed).await.is_err()
    {
        tracing::warn!("unable to finish agent audit session");
    }
}
