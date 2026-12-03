use super::{app_with_model, fixture, message, pending_id};
use crate::{
    model::{ModelProvider, TextDelta, ToolDefinition},
    runtime, schedules,
    security::now,
    store,
};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct RoutineChief;

#[async_trait]
impl ModelProvider for RoutineChief {
    async fn complete(&self, system: &str, input: &str) -> Result<String> {
        if system.starts_with("Review this proposed TinyBot tool action") {
            return Ok(
                json!({"verdict":"allow","reason":"The user requested a routine."}).to_string(),
            );
        }
        let context: Value = serde_json::from_str(input)?;
        let result = if system.starts_with("Write one short, casual chat sentence") {
            json!({"text":"Review will check the draft."})
        } else if system.starts_with("You are a temporary helper") {
            assert!(context["brief"].as_str().unwrap().contains("First result"));
            json!({"kind":"reply","text":"Helper result"})
        } else if let Some(routine) = context.get("routine") {
            let results = routine["results"].as_array().unwrap();
            match results.len() {
                0 => {
                    assert_eq!(routine["current"]["instruction"], "Draft a summary.");
                    json!({"kind":"tool","name":"record_routine_step","args":{"index":0,"result":"First result"}})
                }
                1 => {
                    assert_eq!(routine["current"]["agent"], "routine-helper");
                    json!({"kind":"tool","name":"record_routine_step","args":{"index":1}})
                }
                2 => {
                    assert_eq!(results[1], "Helper result");
                    json!({"kind":"reply","text":"The routine finished."})
                }
                _ => unreachable!(),
            }
        } else if context["history"].as_array().unwrap().iter().any(|event| {
            event["role"] == "tool" && event["text"].as_str().unwrap().contains("\"revision\":0")
        }) {
            json!({"kind":"reply","text":"I saved the routine."})
        } else {
            json!({"kind":"tool","name":"save_routine","args":{"title":"Weekly brief","input":"Summarize and review.",
                "steps":[{"instruction":"Draft a summary."},{"instruction":"Check the draft.","agent":"routine-helper"}]}})
        };
        Ok(result.to_string())
    }
}

#[tokio::test]
async fn a_chat_routine_requires_approval_and_keeps_chief_and_helper_steps_in_order() {
    let db = fixture().await;
    sqlx::query("INSERT INTO agents (id,owner,name,instructions,tools) VALUES('routine-helper','1','Review','Review the draft','[]')")
        .execute(&db).await.unwrap();
    let app = app_with_model(&db, Arc::new(RoutineChief));
    message(&db, 1, "1", "Save this review process as a routine.").await;
    let task = store::claim(&db).await.unwrap().unwrap();
    runtime::work(&app, &task).await.unwrap();
    assert!(schedules::list(&db, "1").await.unwrap().is_empty());
    let approval = pending_id(&db, &task, "approve").await;
    store::respond(&db, "1", &approval, true).await.unwrap();
    let task = store::claim(&db).await.unwrap().unwrap();
    runtime::work(&app, &task).await.unwrap();
    let routine = schedules::list(&db, "1").await.unwrap().pop().unwrap();
    assert_eq!(routine.state, "manual");
    let run = schedules::run_now(&db, "1", &routine.id, routine.revision, "run", now(), None)
        .await
        .unwrap();
    let task = store::claim(&db).await.unwrap().unwrap();
    assert_eq!(run, task.id);
    runtime::work(&app, &task).await.unwrap();
    let result: String = sqlx::query_scalar("SELECT results FROM schedule_runs WHERE task=?")
        .bind(&run)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(result, r#"["First result","Helper result"]"#);
    let reply: String =
        sqlx::query_scalar("SELECT body FROM outbox WHERE task=? ORDER BY id DESC LIMIT 1")
            .bind(&run)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(reply, "The routine finished.");
}

struct PreviewModel;

#[async_trait]
impl ModelProvider for PreviewModel {
    async fn complete(&self, _: &str, _: &str) -> Result<String> {
        unreachable!()
    }

    async fn complete_turn(
        &self,
        instructions: &str,
        input: &str,
        tools: &[ToolDefinition],
        _: Option<&mut TextDelta<'_>>,
    ) -> Result<String> {
        assert!(tools.is_empty());
        assert!(instructions.contains("Never claim any tool"));
        let input: Value = serde_json::from_str(input)?;
        assert_eq!(
            input,
            json!({"instructions":"Review meeting notes.",
            "sample":"Sample decision: ship on Friday.","steps":["Draft a private note."]})
        );
        Ok(json!({"text":"I would draft a note with the Friday decision."}).to_string())
    }
}

#[tokio::test]
async fn a_routine_dry_run_simulates_saved_steps_without_running_tools() {
    let db = fixture().await;
    let app = app_with_model(&db, Arc::new(PreviewModel));
    let time = now();
    let schedule = schedules::save_routine(
        &db,
        "1",
        schedules::RoutineRequest {
            title: "Meeting notes".into(),
            input: "Review meeting notes.".into(),
            at: None,
            cron: None,
            steps: vec![schedules::RoutineStep {
                instruction: "Draft a private note.".into(),
                agent: None,
            }],
        },
        None,
        time,
        None,
    )
    .await
    .unwrap();
    assert!(
        schedules::queue_preview(&db, "2", &schedule.id, 0, "foreign", "sample", time)
            .await
            .is_err()
    );
    let sample = "Sample decision: ship on Friday.";
    let preview = schedules::queue_preview(&db, "1", &schedule.id, 0, "fixture", sample, time)
        .await
        .unwrap();
    assert_eq!(
        schedules::queue_preview(&db, "1", &schedule.id, 0, "fixture", sample, time)
            .await
            .unwrap(),
        preview
    );
    let task = store::claim(&db).await.unwrap().unwrap();
    assert_eq!(task.id, preview);
    let live = schedules::run_now(&db, "1", &schedule.id, 0, "live", time, None)
        .await
        .unwrap();
    assert_ne!(live, preview);
    runtime::work(&app, &task).await.unwrap();
    assert_eq!(
        store::claim_outbox(&db).await.unwrap().unwrap().body,
        "Dry run\n\nI would draft a note with the Friday decision."
    );
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM task_tool_attempts WHERE task=?")
        .bind(&preview)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(attempts, 0);
    assert!(
        store::list_tasks(&db, "1")
            .await
            .unwrap()
            .iter()
            .all(|item| item.id != preview)
    );
}

#[tokio::test]
async fn a_signed_webhook_queues_one_run_and_cannot_replay_after_revision_change() {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    use tower_service::Service;

    let db = fixture().await;
    let app = Arc::new(app_with_model(&db, Arc::new(PreviewModel)));
    let time = now();
    let routine = schedules::save_routine(
        &db,
        "1",
        schedules::RoutineRequest {
            title: "Inbound briefing".into(),
            input: "Draft a briefing.".into(),
            at: None,
            cron: Some("0 9 * * *".into()),
            steps: vec![schedules::RoutineStep {
                instruction: "Read the latest status.".into(),
                agent: None,
            }],
        },
        None,
        time,
        None,
    )
    .await
    .unwrap();
    let owner = super::signed_mini_init(&app, 1);
    let other = super::signed_mini_init(&app, 2);
    let mini = |identity: &str, action: &str, data: Value| {
        Request::builder()
            .method("POST")
            .uri("/api/mini")
            .header("origin", &app.origin)
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"init":identity,"action":action,"data":data}).to_string(),
            ))
            .unwrap()
    };
    let mut router = crate::web::router(app.clone()).await.unwrap();
    let enable = json!({"id":routine.id,"revision":0});
    assert!(
        !router
            .call(mini(&other, "enable-schedule-webhook", enable.clone()))
            .await
            .unwrap()
            .status()
            .is_success()
    );
    let enabled = router
        .call(mini(&owner, "enable-schedule-webhook", enable))
        .await
        .unwrap();
    assert_eq!(enabled.status(), StatusCode::OK);
    let hook: Value = serde_json::from_slice(
        &axum::body::to_bytes(enabled.into_body(), 4096)
            .await
            .unwrap(),
    )
    .unwrap();
    let secret = hook["secret"].as_str().unwrap();
    let hook_id = hook["id"].as_str().unwrap();
    let read = router
        .call(mini(&owner, "schedule-webhook", json!({"id":routine.id})))
        .await
        .unwrap();
    assert_eq!(read.status(), StatusCode::OK);
    let metadata: Value =
        serde_json::from_slice(&axum::body::to_bytes(read.into_body(), 4096).await.unwrap())
            .unwrap();
    assert_eq!(metadata["webhook"]["id"], hook_id);
    assert!(metadata["webhook"]["secret"].is_null());
    let body = r#"{"event_id":"fixture-first"}"#;
    let request = |body: &str, at: i64, signed: bool| {
        let timestamp = at.to_string();
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(timestamp.as_bytes());
        mac.update(b".");
        mac.update(body.as_bytes());
        let signature = if signed {
            hex::encode(mac.finalize().into_bytes())
        } else {
            "0".repeat(64)
        };
        Request::builder()
            .method("POST")
            .uri(format!("/hooks/routine/{hook_id}"))
            .header("x-tinybot-timestamp", timestamp)
            .header("x-tinybot-signature", signature)
            .body(Body::from(body.to_owned()))
            .unwrap()
    };
    use futures::FutureExt;
    for (event, at, signed, expected, queued) in [
        (body, time, false, StatusCode::UNAUTHORIZED, false),
        (body, time - 301, true, StatusCode::UNAUTHORIZED, false),
        (body, time, true, StatusCode::ACCEPTED, true),
        (body, time, true, StatusCode::ACCEPTED, false),
        (
            r#"{"event_id":"fixture-second"}"#,
            time,
            true,
            StatusCode::CONFLICT,
            false,
        ),
    ] {
        assert_eq!(
            router
                .clone()
                .call(request(event, at, signed))
                .await
                .unwrap()
                .status(),
            expected
        );
        assert_eq!(app.task_ready.notified().now_or_never().is_some(), queued);
        assert_eq!(
            app.delivery_ready.notified().now_or_never().is_some(),
            queued
        );
    }
    let runs =
        serde_json::to_value(schedules::history(&db, "1", &routine.id).await.unwrap()).unwrap();
    assert_eq!(runs.as_array().unwrap().len(), 1);
    assert_eq!(runs[0]["trigger"], "webhook");
    schedules::set_paused(&db, "1", &routine.id, 0, true, time)
        .await
        .unwrap();
    assert_eq!(
        router
            .call(request(body, time, true))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let revoked = router
        .call(mini(
            &owner,
            "revoke-schedule-webhook",
            json!({"id":routine.id,"hook":hook_id}),
        ))
        .await
        .unwrap();
    assert_eq!(revoked.status(), StatusCode::OK);
}

struct ChangeModel(AtomicUsize);

#[async_trait]
impl ModelProvider for ChangeModel {
    async fn complete(&self, instructions: &str, input: &str) -> Result<String> {
        let data: Value = serde_json::from_str(input)?;
        if instructions.starts_with("Compare these two results") {
            assert_eq!(data["previous"], "The release is Friday.");
            let changed = data["current"].as_str().unwrap().contains("Monday");
            return Ok(json!({"changed":changed}).to_string());
        }
        if data["routine"]["current"].is_object() {
            return Ok(json!({"kind":"tool","name":"record_routine_step","args":{"index":0,"result":"Confirmed source"}}).to_string());
        }
        let replies = [
            "The release is Friday.",
            "Friday is the release date.",
            "The release is Monday.",
        ];
        let text = replies[self.0.fetch_add(1, Ordering::SeqCst)];
        Ok(json!({"kind":"reply","text":text}).to_string())
    }
}

#[tokio::test]
async fn a_change_only_routine_compares_against_the_last_delivered_result() {
    let db = fixture().await;
    let app = app_with_model(&db, Arc::new(ChangeModel(AtomicUsize::new(0))));
    let time = now();
    let schedule = schedules::save_routine(
        &db,
        "1",
        schedules::RoutineRequest {
            title: "Release watch".into(),
            input: "Report the release date.".into(),
            at: None,
            cron: Some("*/5 * * * *".into()),
            steps: vec![schedules::RoutineStep {
                instruction: "Review the source.".into(),
                agent: None,
            }],
        },
        None,
        time,
        None,
    )
    .await
    .unwrap();
    let policy: schedules::Policy = serde_json::from_value(json!({
        "catch_up":"coalesce","notify_changes":true,
    }))
    .unwrap();
    schedules::set_policy(&db, "1", &schedule.id, 0, policy)
        .await
        .unwrap();

    for (index, expected) in [
        Some("The release is Friday."),
        None,
        Some("The release is Monday."),
    ]
    .into_iter()
    .enumerate()
    {
        let due = schedule.next_run.unwrap() + i64::try_from(index).unwrap() * 300;
        schedules::dispatch(&db, due).await.unwrap();
        let task = store::claim(&db).await.unwrap().unwrap();
        runtime::work(&app, &task).await.unwrap();
        let sent = store::claim_outbox(&db).await.unwrap();
        assert_eq!(sent.as_ref().map(|item| item.body.as_str()), expected);
        if let Some(item) = sent {
            sqlx::query("UPDATE outbox SET state='sent',body='' WHERE id=?")
                .bind(item.id)
                .execute(&db)
                .await
                .unwrap();
        } else {
            let state: String =
                sqlx::query_scalar("SELECT notification_state FROM schedule_runs WHERE task=?")
                    .bind(task.id)
                    .fetch_one(&db)
                    .await
                    .unwrap();
            assert_eq!(state, "unchanged");
        }
    }
}

struct RetainedResultChief;

#[async_trait]
impl ModelProvider for RetainedResultChief {
    async fn complete(&self, _: &str, _: &str) -> Result<String> {
        unreachable!()
    }

    async fn complete_turn(
        &self,
        _: &str,
        input: &str,
        tools: &[ToolDefinition],
        _: Option<&mut TextDelta<'_>>,
    ) -> Result<String> {
        let context: Value = serde_json::from_str(input)?;
        let history = context["history"].as_array().unwrap();
        let last = history.last().unwrap();
        if last["role"] == "tool" {
            let retained: Value = serde_json::from_str(last["text"].as_str().unwrap())?;
            assert_eq!(retained["routines"].as_array().unwrap().len(), 1);
            assert_eq!(retained["routines"][0]["title"], "Release watch");
            let [late, early] = retained["results"].as_array().unwrap().as_slice() else {
                panic!("expected the two delivered runs for October 25");
            };
            assert_eq!(late["local_start"], "2026-10-25T23:55:00+01:00");
            assert_eq!(late["text"], "Late run");
            assert_eq!(early["local_start"], "2026-10-25T00:05:00+02:00");
            assert_eq!(early["text"], "Early run");
            return Ok(json!({"kind":"reply","text":"Late run and early run"}).to_string());
        }
        let tool = tools
            .iter()
            .find(|tool| tool.name == "read_routine_results")
            .expect("personal Chief should have the routine results tool");
        assert_eq!(tool.input_schema["properties"]["date"]["format"], "date");
        Ok(json!({
            "kind":"tool","name":tool.name,
            "args":{"title":" release WATCH ","date":"2026-10-25","limit":2}
        })
        .to_string())
    }
}

#[tokio::test]
async fn chief_reads_a_named_routine_on_the_requested_local_date() {
    let db = fixture().await;
    sqlx::query("UPDATE users SET time_zone='Europe/Amsterdam' WHERE id='1'")
        .execute(&db)
        .await
        .unwrap();
    let app = app_with_model(&db, Arc::new(RetainedResultChief));
    let mut owned = Vec::new();
    for (title, owner) in [
        ("Agenda", "1"),
        ("Release watch", "2"),
        ("Release watch", "1"),
    ] {
        let saved = schedules::save_routine(
            &db,
            owner,
            schedules::RoutineRequest {
                title: title.into(),
                input: "Report the release date.".into(),
                at: None,
                cron: None,
                steps: vec![schedules::RoutineStep {
                    instruction: "Check the release calendar.".into(),
                    agent: None,
                }],
            },
            None,
            now(),
            None,
        )
        .await
        .unwrap();
        if owner == "1" {
            owned.push(saved.id);
        }
    }
    let [agenda, release] = owned.as_slice() else {
        panic!("expected two owned routines");
    };
    for (routine, start, text) in [
        (agenda, "2026-10-25T09:00:00Z", "Unrelated agenda result"),
        (release, "2026-10-24T20:00:00Z", "Before the requested day"),
        (release, "2026-10-24T22:05:00Z", "Early run"),
        (release, "2026-10-25T22:55:00Z", "Late run"),
        (release, "2026-10-25T23:00:00Z", "After the requested day"),
    ] {
        let time = chrono::DateTime::parse_from_rfc3339(start)
            .unwrap()
            .timestamp();
        let run = schedules::run_now(&db, "1", routine, 0, start, time, None)
            .await
            .unwrap();
        let task = store::claim(&db).await.unwrap().unwrap();
        assert_eq!(task.id, run);
        store::settle_reply(&db, &task, text, &[]).await.unwrap();
        let delivery = store::claim_outbox(&db).await.unwrap().unwrap();
        assert_eq!(delivery.body, text);
        sqlx::query("UPDATE outbox SET state='sent',body='' WHERE id=?")
            .bind(delivery.id)
            .execute(&db)
            .await
            .unwrap();
    }

    store::ingest_telegram(
        &db,
        "1",
        9,
        "1",
        "Read the Release watch results for October 25, 2026.",
        9,
    )
    .await
    .unwrap();
    let task = store::claim(&db).await.unwrap().unwrap();
    runtime::work(&app, &task).await.unwrap();
    let reply = store::claim_outbox(&db).await.unwrap().unwrap();
    assert_eq!(reply.body, "Late run and early run");
}
