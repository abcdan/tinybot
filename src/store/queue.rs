use super::{Task, replies};
use crate::security::{clip, now};
use anyhow::Result;
use sqlx::{Executor, Sqlite, SqlitePool, Transaction};

pub async fn list_tasks<'a>(
    db: impl Executor<'a, Database = Sqlite>,
    user: &str,
) -> Result<Vec<Task>> {
    Ok(sqlx::query_as(
        "SELECT t.* FROM tasks t WHERE t.user=? AND t.chief_chat=1 AND t.state<>'revoked'
         AND (t.shared_memory_pair IS NULL OR EXISTS(SELECT 1 FROM available_shared_memory_pairs p
         WHERE p.id=t.shared_memory_pair AND (p.owner=t.user OR p.guest=t.user)))
         AND (t.agent IS NULL OR EXISTS(SELECT 1 FROM agents a WHERE a.id=t.agent
         AND (a.owner=t.user OR EXISTS(SELECT 1 FROM grants g WHERE g.agent=a.id AND g.member=t.user))))
         ORDER BY t.state IN ('completed','cancelled'), t.updated DESC, t.id LIMIT 40",
    )
    .bind(user)
    .fetch_all(db)
    .await?)
}

pub async fn select_task(db: &SqlitePool, user: &str, task: &str) -> Result<bool> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let selected = select_task_in(&mut tx, user, task).await?;
    tx.commit().await?;
    Ok(selected)
}

pub(super) async fn select_task_in(
    tx: &mut Transaction<'_, Sqlite>,
    user: &str,
    task: &str,
) -> Result<bool> {
    let changed=sqlx::query("UPDATE users SET active_task=? WHERE id=? AND suspended_at IS NULL AND EXISTS(SELECT 1 FROM tasks t WHERE t.id=?
        AND t.user=users.id AND t.chief_chat=1 AND t.state NOT IN ('cancelled','revoked')
        AND (t.shared_memory_pair IS NULL OR EXISTS(SELECT 1 FROM available_shared_memory_pairs p
        WHERE p.id=t.shared_memory_pair AND (p.owner=t.user OR p.guest=t.user)))
        AND (t.agent IS NULL OR EXISTS(SELECT 1 FROM agents a WHERE a.id=t.agent
        AND (a.owner=t.user OR EXISTS(SELECT 1 FROM grants g WHERE g.agent=a.id AND g.member=t.user)))))")
        .bind(task).bind(user).bind(task).execute(&mut **tx).await?.rows_affected();
    if changed == 1 {
        sqlx::query(
            "UPDATE tasks SET state='idle',revision=revision+1,updated=?
             WHERE id=? AND user=? AND state='completed'",
        )
        .bind(now())
        .bind(task)
        .bind(user)
        .execute(&mut **tx)
        .await?;
    }
    Ok(changed == 1)
}

pub async fn recover(db: &SqlitePool) -> Result<()> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("UPDATE tasks SET state='queued' WHERE state='running'")
        .execute(&mut *tx)
        .await?;
    // A message interrupted by a restart might already be visible in Telegram.
    sqlx::query(
        "UPDATE outbox SET state='uncertain',body='',button=NULL,widget=NULL,retry_at=0
         WHERE state='sending' AND reaction_event IS NULL",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE outbox SET state='queued' WHERE state='sending' AND reaction_event IS NOT NULL",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE pending SET state='lost' WHERE kind='form' AND state IN ('waiting','approved')",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE pending SET state=CASE WHEN kind IN ('approve','form-submit','email-send') THEN 'uncertain' ELSE 'interrupted' END
        WHERE state='executing'").execute(&mut *tx).await?;
    sqlx::query("UPDATE pending SET state='lost' WHERE kind='form-submit' AND state='approved'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO events(task,role,body) SELECT task,'tool',CASE WHEN state='uncertain' THEN
        'An external action may already have run. Tell the user and reconcile before trying it again.'
        ELSE 'The private form expired when TinyBot restarted. Request a fresh form if still needed.' END
        FROM pending WHERE state IN ('uncertain','lost') AND task IS NOT NULL")
        .execute(&mut *tx).await?;
    sqlx::query(
        "UPDATE tasks SET state='uncertain' WHERE state IN ('queued','waiting') AND id IN
        (SELECT task FROM pending WHERE state='uncertain')",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO outbox(user,task,agent,body) SELECT user,id,agent,
        'An approved action was interrupted. Check the destination, then send /reconcile to continue.'
        FROM tasks WHERE state='uncertain' AND id IN (SELECT task FROM pending WHERE state='uncertain')")
        .execute(&mut *tx).await?;
    sqlx::query(
        "UPDATE tasks SET state='queued' WHERE state='waiting' AND id IN
        (SELECT task FROM pending WHERE state='lost')",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE pending SET state='reconciled' WHERE state IN ('uncertain','lost')")
        .execute(&mut *tx)
        .await?;
    crate::audit::recover(&mut tx).await?;
    crate::audit::prune(&mut tx).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn expire(db: &SqlitePool) -> Result<()> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    crate::audit::prune(&mut tx).await?;
    super::settings_history::prune(&mut tx).await?;
    super::artifacts::prune(&mut tx).await?;
    super::outputs::prune_media(&mut tx).await?;
    sqlx::query(
        "UPDATE pending SET state='expiring' WHERE expires<? AND state IN ('waiting','approved')",
    )
    .bind(now())
    .execute(&mut *tx)
    .await?;
    super::settings_history::expire_reviews(&mut tx).await?;
    sqlx::query("INSERT INTO events(task,role,body) SELECT task,'tool','The pending request expired. Tell the user.'
        FROM pending WHERE state='expiring' AND task IS NOT NULL").execute(&mut *tx).await?;
    sqlx::query(
        "UPDATE tasks SET state='queued' WHERE state='waiting' AND id IN
        (SELECT task FROM pending WHERE state='expiring')",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE pending SET state='expired' WHERE state='expiring'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM invitations WHERE expires<?")
        .bind(now())
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM bot_invitations WHERE member IS NULL AND expires<?")
        .bind(now() - crate::audit::RETENTION)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM pending WHERE expires<? AND state<>'executing'")
        .bind(now() - 86400)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM suggested_replies WHERE expires<?")
        .bind(now())
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "DELETE FROM outbox WHERE id < (SELECT max(id)-10000 FROM outbox)
        AND state IN ('sent','uncertain','failed','skipped')
        AND NOT EXISTS(SELECT 1 FROM mail_messages m WHERE m.notice=outbox.id OR m.preview=outbox.id)",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn has_access(db: &SqlitePool, user: &str, agent: Option<&str>) -> Result<bool> {
    if !super::invitations::available(db, user).await? {
        return Ok(false);
    }
    let Some(agent) = agent else { return Ok(true) };
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM agents a WHERE a.id=? AND
        (a.owner=? OR EXISTS(SELECT 1 FROM grants g WHERE g.agent=a.id AND g.member=?)))",
    )
    .bind(agent)
    .bind(user)
    .bind(user)
    .fetch_one(db)
    .await?)
}

pub async fn current(db: &SqlitePool, task: &Task) -> Result<bool> {
    let valid = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM tasks t WHERE id=? AND user=? AND revision=?
        AND state IN ('running','waiting') AND (t.shared_memory_pair IS NULL OR EXISTS(
        SELECT 1 FROM available_shared_memory_pairs p WHERE p.id=t.shared_memory_pair AND (p.owner=t.user OR p.guest=t.user))))",
    )
    .bind(&task.id)
    .bind(&task.user)
    .bind(task.revision)
    .fetch_one(db)
    .await?;
    Ok(valid && has_access(db, &task.user, task.agent.as_deref()).await?)
}

pub async fn claim(db: &SqlitePool) -> Result<Option<Task>> {
    Ok(sqlx::query_as(
        "UPDATE tasks SET state='running' WHERE id=(SELECT id FROM tasks q WHERE state='queued'
        AND EXISTS(SELECT 1 FROM users u WHERE u.id=q.user AND u.suspended_at IS NULL)
        AND (q.shared_memory_pair IS NULL OR EXISTS(SELECT 1 FROM available_shared_memory_pairs p
        WHERE p.id=q.shared_memory_pair AND (p.owner=q.user OR p.guest=q.user)))
        AND NOT EXISTS(SELECT 1 FROM tasks r WHERE r.user=q.user AND r.state='running')
        AND NOT EXISTS(SELECT 1 FROM pending p WHERE p.task=q.id AND p.state='executing')
        ORDER BY updated,id LIMIT 1) RETURNING *",
    )
    .fetch_optional(db)
    .await?)
}

pub async fn settle(
    db: &SqlitePool,
    task: &Task,
    state: &str,
    message: Option<&str>,
) -> Result<()> {
    settle_task(db, task, state, message, &[], None).await
}

pub async fn settle_reply(
    db: &SqlitePool,
    task: &Task,
    message: &str,
    suggestions: &[&str],
) -> Result<()> {
    settle_task(db, task, "idle", Some(message), suggestions, None).await
}

pub async fn settle_widget(
    db: &SqlitePool,
    task: &Task,
    card: &crate::channel::Card,
    suggestions: &[&str],
) -> Result<()> {
    let widget = serde_json::to_string(card)?;
    let message = card.plain_text();
    settle_task(db, task, "idle", Some(&message), suggestions, Some(&widget)).await
}

pub(super) async fn settle_state(
    tx: &mut Transaction<'_, Sqlite>,
    task: &Task,
    state: &str,
) -> Result<bool> {
    let revision: Option<i64> = sqlx::query_scalar(
        "UPDATE tasks SET state=CASE WHEN revision=? THEN ? ELSE 'queued' END,updated=?
         WHERE id=? AND state='running' RETURNING revision",
    )
    .bind(task.revision)
    .bind(state)
    .bind(now())
    .bind(&task.id)
    .fetch_optional(&mut **tx)
    .await?;
    let settled = revision == Some(task.revision);
    if settled {
        crate::audit::mark_task(tx, task, state).await?;
    }
    Ok(settled)
}

async fn settle_task(
    db: &SqlitePool,
    task: &Task,
    state: &str,
    message: Option<&str>,
    suggestions: &[&str],
    widget: Option<&str>,
) -> Result<()> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    if settle_state(&mut tx, task, state).await?
        && let Some(message) = message
    {
        let assistant_event =
            sqlx::query("INSERT INTO events(task,role,body) VALUES(?,'assistant',?)")
                .bind(&task.id)
                .bind(message)
                .execute(&mut *tx)
                .await?
                .last_insert_rowid();
        if state == "idle" && widget.is_none() {
            crate::schedules::notifications::record_result(&mut tx, task, assistant_event).await?;
        }
        let parts = if widget.is_some() {
            vec![message.into()]
        } else {
            crate::channel::telegram_reply_parts(message)
        };
        let mut parts = parts.into_iter().peekable();
        while let Some(part) = parts.next() {
            let outbox = sqlx::query(
                    "INSERT INTO outbox(user,task,agent,body,widget,assistant_event_id,reply_to_message_id)
                     VALUES(?,?,?,?,?,?,(SELECT CASE WHEN telegram_reply_message_id IS NOT NULL
                        THEN COALESCE(telegram_message_id, telegram_reply_message_id) END
                        FROM events WHERE task=? AND role='user' ORDER BY id DESC LIMIT 1))",
                )
                    .bind(&task.user)
                    .bind(&task.id)
                    .bind(&task.agent)
                    .bind(part.as_ref())
                    .bind(widget)
                    .bind(assistant_event)
                    .bind(&task.id)
                    .execute(&mut *tx)
                    .await?
                    .last_insert_rowid();
            if parts.peek().is_none() {
                replies::insert(&mut tx, outbox, task.revision, suggestions).await?;
            }
        }
    }
    tx.commit().await?;
    Ok(())
}

pub async fn append(db: &SqlitePool, task: &str, role: &str, body: &str) -> Result<()> {
    sqlx::query("INSERT INTO events(task,role,body) VALUES(?,?,?)")
        .bind(task)
        .bind(role)
        .bind(clip(body, 12000))
        .execute(db)
        .await?;
    Ok(())
}

pub async fn history(db: &SqlitePool, task: &str) -> Result<Vec<(i64, String, String)>> {
    let mut rows =
        sqlx::query_as("SELECT id,role,body FROM events WHERE task=? ORDER BY id DESC LIMIT 180")
            .bind(task)
            .fetch_all(db)
            .await?;
    let rows: &mut Vec<(i64, String, String)> = &mut rows;
    rows.reverse();
    Ok(std::mem::take(rows))
}

pub async fn compaction_batch(
    db: &SqlitePool,
    task: &str,
    before: i64,
) -> Result<Vec<(i64, String, String)>> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id,role,body FROM events WHERE task=?1 AND id<COALESCE((
             SELECT min(pending.id) FROM events pending WHERE pending.task=?1 AND pending.id<?2
             AND EXISTS(SELECT 1 FROM outbox o WHERE o.assistant_event_id=pending.id
                 AND o.state IN ('queued','sending'))
         ),?2)
         AND id IS NOT (SELECT max(id) FROM events WHERE task=?1 AND role='user')
        ORDER BY id LIMIT 28",
    )
    .bind(task)
    .bind(before)
    .fetch_all(db)
    .await?;
    let mut bytes = 0;
    Ok(rows
        .into_iter()
        .map(|(id, role, text)| (id, role, clip(&text, 12000).to_owned()))
        .take_while(|(_, _, text)| {
            bytes += text.len();
            bytes <= 28000
        })
        .collect())
}

const COMPACTION_SCOPE: &str = "t.id=?1 AND t.user=?2 AND t.revision=?3 AND t.summary=?4
    AND t.state IN ('idle','completed')
    AND EXISTS(SELECT 1 FROM users u WHERE u.id=t.user AND u.suspended_at IS NULL)
    AND (t.shared_memory_pair IS NULL OR EXISTS(SELECT 1 FROM available_shared_memory_pairs p
        WHERE p.id=t.shared_memory_pair AND (p.owner=t.user OR p.guest=t.user)))
    AND (t.agent IS NULL OR EXISTS(SELECT 1 FROM agents a WHERE a.id=t.agent
        AND (a.owner=t.user OR EXISTS(SELECT 1 FROM grants g WHERE g.agent=a.id AND g.member=t.user))))";

pub(crate) async fn can_compact(db: &SqlitePool, task: &Task) -> Result<bool> {
    Ok(sqlx::query_scalar(const_format::formatcp!(
        "SELECT EXISTS(SELECT 1 FROM tasks t WHERE {COMPACTION_SCOPE})"
    ))
    .bind(&task.id)
    .bind(&task.user)
    .bind(task.revision)
    .bind(&task.summary)
    .fetch_one(db)
    .await?)
}

pub async fn compact(
    db: &SqlitePool,
    task: &Task,
    boundary: i64,
    summary: &str,
) -> Result<Option<String>> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let changed = sqlx::query(const_format::formatcp!(
        "UPDATE tasks AS t SET summary=?5 WHERE {COMPACTION_SCOPE}"
    ))
    .bind(&task.id)
    .bind(&task.user)
    .bind(task.revision)
    .bind(&task.summary)
    .bind(summary)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if changed == 0 {
        return Ok(None);
    }
    sqlx::query(
        "DELETE FROM events WHERE task=? AND id<=?
         AND id IS NOT (SELECT max(id) FROM events WHERE task=? AND role='user')
         AND NOT EXISTS(SELECT 1 FROM outbox o WHERE o.assistant_event_id=events.id
             AND o.state IN ('queued','sending'))",
    )
    .bind(&task.id)
    .bind(boundary)
    .bind(&task.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(summary.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;

    #[tokio::test]
    async fn restart_clears_an_uncertain_send_and_keeps_a_retryable_reaction() {
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!().run(&db).await.unwrap();
        for user in ["42", "43"] {
            store::seed(&db, user).await.unwrap();
            sqlx::query("UPDATE users SET provider='codex' WHERE id=?")
                .bind(user)
                .execute(&db)
                .await
                .unwrap();
        }

        store::ingest_telegram(&db, "42", 1, "42", "Show my report.", 51)
            .await
            .unwrap();
        let task = claim(&db).await.unwrap().unwrap();
        let report = crate::channel::Card::new("Report", "Private fixture result.", &[]).unwrap();
        settle_widget(&db, &task, &report, &[]).await.unwrap();
        store::ingest_telegram(&db, "42", 2, "43", "Acknowledge this.", 52)
            .await
            .unwrap();
        let reaction_task = claim(&db).await.unwrap().unwrap();
        assert!(
            store::queue_reaction(&db, &reaction_task, "👍")
                .await
                .unwrap()
        );
        settle(&db, &reaction_task, "idle", None).await.unwrap();

        let message = store::claim_delivery(&db).await.unwrap().unwrap();
        assert_eq!(message.user, "42");
        assert!(message.widget.is_some());
        let reaction = store::claim_delivery(&db).await.unwrap().unwrap();
        assert_eq!(reaction.user, "43");
        assert!(reaction.reaction_event.is_some());
        recover(&db).await.unwrap();

        let saved: (String, String, Option<String>, Option<String>) =
            sqlx::query_as("SELECT state,body,button,widget FROM outbox WHERE id=?")
                .bind(message.id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(saved, ("uncertain".into(), String::new(), None, None));
        let receipt: String =
            sqlx::query_scalar("SELECT state FROM audit_deliveries WHERE outbox=?")
                .bind(message.id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(receipt, "uncertain");
        let history = history(&db, &task.id).await.unwrap();
        assert!(
            history
                .iter()
                .any(|(_, role, text)| role == "assistant"
                    && text.contains("Private fixture result."))
        );

        let retried = store::claim_delivery(&db).await.unwrap().unwrap();
        assert_eq!(retried.id, reaction.id);
        assert_eq!(retried.body, "👍");
        assert_eq!(
            store::reaction_target(&db, &retried).await.unwrap(),
            Some(52)
        );
        assert!(store::claim_delivery(&db).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn compaction_waits_at_the_earliest_undelivered_reply() {
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!().run(&db).await.unwrap();
        store::seed(&db, "42").await.unwrap();
        sqlx::query("UPDATE users SET provider='codex' WHERE id='42'")
            .execute(&db)
            .await
            .unwrap();
        store::ingest(&db, "42", "fixture", 1, "42", "Write a long reply.")
            .await
            .unwrap();
        let task = claim(&db).await.unwrap().unwrap();
        settle_reply(&db, &task, &"a".repeat(5000), &[])
            .await
            .unwrap();
        store::ingest(&db, "42", "fixture", 2, "42", "Follow-up request.")
            .await
            .unwrap();
        let task = claim(&db).await.unwrap().unwrap();
        append(&db, &task.id, "tool", "Result from the follow-up.")
            .await
            .unwrap();

        let original = history(&db, &task.id).await.unwrap();
        let [first_request, reply, _, followup_result] = original.as_slice() else {
            panic!("expected both requests and their results");
        };
        let before = followup_result.0 + 1;
        let batch = compaction_batch(&db, &task.id, before).await.unwrap();
        assert_eq!(batch.as_slice(), std::slice::from_ref(first_request));

        let mut delivered = 0;
        while let Some(part) = store::claim_outbox(&db).await.unwrap() {
            let while_sending = compaction_batch(&db, &task.id, before).await.unwrap();
            assert_eq!(while_sending, batch);
            sqlx::query("UPDATE outbox SET state='sent' WHERE id=?")
                .bind(part.id)
                .execute(&db)
                .await
                .unwrap();
            delivered += 1;
        }
        assert_eq!(delivered, 2);

        let boundary = batch.last().unwrap().0;
        assert!(!can_compact(&db, &task).await.unwrap());
        settle(&db, &task, "idle", None).await.unwrap();
        assert!(can_compact(&db, &task).await.unwrap());
        assert!(
            compact(&db, &task, boundary, "The user asked for a long reply.")
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(history(&db, &task.id).await.unwrap(), original[1..]);
        let resumed_batch = compaction_batch(&db, &task.id, before).await.unwrap();
        assert_eq!(resumed_batch, [reply.clone(), followup_result.clone()]);
    }
}
