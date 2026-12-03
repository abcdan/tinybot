use super::{app_with_model, fixture, signed_mini_init};
use crate::{
    App,
    model::{ModelProvider, TextDelta, ToolDefinition},
    runtime, store, web,
};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;

const DEFAULT_IMAGE: &str = "google/gemini-3.1-flash-image";
const PRO_IMAGE: &str = "google/gemini-3-pro-image";

struct SettingsChief;

#[async_trait]
impl ModelProvider for SettingsChief {
    async fn complete(&self, system: &str, _: &str) -> Result<String> {
        if system.starts_with("Return JSON with authorized") {
            return Ok(json!({"authorized":true}).to_string());
        }
        unreachable!("settings use the normal Chief tool protocol")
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
        let request = context["latest_request"].as_str().unwrap();
        let has_tool = |name: &str| tools.iter().any(|tool| tool.name == name);
        if request == "Scheduled settings check" {
            assert!(!has_tool("read_settings") && !has_tool("configure_settings"));
            return Ok(json!({"kind":"reply","text":"Scheduled task completed."}).to_string());
        }
        assert!(has_tool("read_settings") && has_tool("configure_settings"));
        match (request, last["role"].as_str()) {
            ("Use my existing connections automatically",Some("user"))=>Ok(json!({"kind":"tool","name":"manage_account","args":{"action":"connection-policy","data":{"id":"all","automatic":true}}}).to_string()),
            ("Use my existing connections automatically",Some("tool"))=>Ok(json!({"kind":"reply","text":"Connections updated."}).to_string()),
            ("Switch to Amsterdam time",Some("user"))=>Ok(json!({"kind":"tool","name":"configure_settings","args":{"apply":true,"fields":["time_zone"],"values":{"time_zone":"Europe/Amsterdam"}}}).to_string()),
            ("Switch to Amsterdam time",Some("tool"))=>Ok(json!({"kind":"reply","text":"Timezone set."}).to_string()),
            ("Show my settings", Some("user")) => {
                Ok(json!({"kind":"tool","name":"read_settings","args":{}}).to_string())
            }
            ("Show my settings", Some("tool")) => {
                let settings: Value = serde_json::from_str(last["text"].as_str().unwrap())?;
                let output = settings.to_string();
                assert!(output.contains("Europe/London"));
                assert!(output.contains("Current Chief"));
                assert!(!output.contains("fixture-connector-secret"));
                assert!(!output.contains("private-endpoint"));
                assert!(!output.contains("Other account"));
                assert_eq!(settings["settings"]["image_model"], DEFAULT_IMAGE);
                assert!(output.contains(PRO_IMAGE));
                Ok(json!({"kind":"reply","text":"Your timezone is Europe/London."}).to_string())
            }
            ("Use Gemini Nano Banana Pro for images", Some("user")) => {
                Ok(json!({"kind":"tool","name":"configure_settings","args":{
                    "fields":["image_model"],"values":{"image_model":PRO_IMAGE}
                }})
                .to_string())
            }
            ("Rename yourself to Atlas and update my timezone", Some("user")) => {
                Ok(json!({"kind":"tool","name":"configure_settings","args":{
                    "fields":["chief_name","time_zone"],
                    "values":{"chief_name":"Atlas"}
                }})
                .to_string())
            }
            ("Rename yourself to Atlas and update my timezone", Some("tool")) => {
                Ok(json!({"kind":"reply","text":"I confirmed your settings request."}).to_string())
            }
            _ => panic!("unexpected settings turn"),
        }
    }
}

struct MiniFixture {
    client: reqwest::Client,
    endpoint: String,
    origin: String,
    owner: String,
    other: String,
    server: tokio::task::JoinHandle<()>,
}

impl MiniFixture {
    async fn start(app: Arc<App>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/api/mini", listener.local_addr().unwrap());
        let origin = app.origin.clone();
        let owner = signed_mini_init(&app, 1);
        let other = signed_mini_init(&app, 2);
        let server = tokio::spawn(async move {
            axum::serve(listener, web::router(app).await.unwrap())
                .await
                .unwrap();
        });
        Self {
            client: reqwest::Client::new(),
            endpoint,
            origin,
            owner,
            other,
            server,
        }
    }

    async fn post(&self, owner: bool, action: &str, data: Value) -> reqwest::Response {
        self.client.post(&self.endpoint).header("origin",&self.origin)
            .json(&json!({"init":if owner { &self.owner } else { &self.other },"action":action,"data":data}))
            .send().await.unwrap()
    }
}

impl Drop for MiniFixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn send(app: &App, update: i64, text: &str) -> store::Task {
    store::ingest_telegram_reply(&app.db, "1", update, "1", text, update, None)
        .await
        .unwrap();
    let task = store::claim(&app.db).await.unwrap().unwrap();
    runtime::work(app, &task).await.unwrap();
    task
}

async fn proposed_form(app: &App, update: i64) -> (String, String) {
    let task = send(
        app,
        update,
        "Rename yourself to Atlas and update my timezone",
    )
    .await;
    let id: String = sqlx::query_scalar(
        "SELECT id FROM pending WHERE task=? AND kind='settings-form' AND state='waiting'",
    )
    .bind(&task.id)
    .fetch_one(&app.db)
    .await
    .unwrap();
    (task.id, id)
}

async fn saved(app: &App) -> (String, String) {
    sqlx::query_as("SELECT chief_name,time_zone FROM users WHERE id='1'")
        .fetch_one(&app.db)
        .await
        .unwrap()
}

#[tokio::test]
async fn chief_reads_redacted_settings_and_applies_only_the_exact_signed_approval() {
    let db = fixture().await;
    let app = Arc::new(app_with_model(&db, Arc::new(SettingsChief)));
    sqlx::query(
        "UPDATE users SET chief_name='Current Chief',time_zone='Europe/London' WHERE id='1'",
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO connectors(id,owner,name,endpoint,auth,credential)
        VALUES('owner-fixture','1','My integration','https://fixture.test/private-endpoint','api','fixture-connector-secret'),
              ('other-fixture','2','Other account','https://other.test/mcp','pending',NULL)")
        .execute(&db).await.unwrap();
    send(&app, 10, "Show my settings").await;
    let (task, form) = proposed_form(&app, 11).await;
    let mini = MiniFixture::start(app.clone()).await;
    let get = json!({"id":form});
    assert_eq!(
        mini.post(false, "get-form", get.clone()).await.status(),
        404
    );
    let form_state: Value = mini
        .post(true, "get-form", get.clone())
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(form_state["kind"], "settings-form");
    assert_eq!(form_state["content"]["fields"][0]["value"], "Atlas");
    assert_eq!(form_state["content"]["fields"][1]["value"], "Europe/London");
    assert!(!mini.post(true, "approve", get).await.status().is_success());

    let input = json!({"id":form,"values":{"chief_name":"Orion","time_zone":"Europe/Amsterdam"}});
    assert!(
        !mini
            .post(false, "answer-settings-form", input.clone())
            .await
            .status()
            .is_success()
    );
    let mut unexpected = input.clone();
    unexpected["values"]["openrouter_key"] = json!("fixture-credential");
    assert!(
        !mini
            .post(true, "answer-settings-form", unexpected)
            .await
            .status()
            .is_success()
    );
    let review: Value = mini
        .post(true, "answer-settings-form", input.clone())
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(review["kind"], "settings-approve");
    let changes = &review["content"]["changes"];
    assert!(
        changes
            .as_array()
            .unwrap()
            .iter()
            .any(|change| { change["before"] == "Current Chief" && change["after"] == "Orion" })
    );
    assert_eq!(
        saved(&app).await,
        ("Current Chief".into(), "Europe/London".into())
    );
    assert!(
        !mini
            .post(true, "answer-settings-form", input)
            .await
            .status()
            .is_success()
    );
    let approve = json!({"id":review["id"]});
    assert!(
        !mini
            .post(false, "approve-settings", approve.clone())
            .await
            .status()
            .is_success()
    );
    assert!(
        !mini
            .post(true, "approve", approve.clone())
            .await
            .status()
            .is_success()
    );
    assert!(
        mini.post(true, "approve-settings", approve.clone())
            .await
            .status()
            .is_success()
    );
    assert!(
        !mini
            .post(true, "approve-settings", approve)
            .await
            .status()
            .is_success()
    );
    assert_eq!(
        saved(&app).await,
        ("Orion".into(), "Europe/Amsterdam".into())
    );
    let audit: Vec<String> = sqlx::query_scalar("SELECT e.detail FROM audit_entries e JOIN audit_sessions s ON s.id=e.session WHERE s.task=?")
        .bind(task).fetch_all(&db).await.unwrap();
    assert!(!audit.join(" ").contains("Orion"));
}

#[tokio::test]
async fn chief_prepares_an_image_model_change_for_signed_approval() {
    let db = fixture().await;
    let app = Arc::new(app_with_model(&db, Arc::new(SettingsChief)));
    let task = send(&app, 13, "Use Gemini Nano Banana Pro for images").await;
    let form: String = sqlx::query_scalar(
        "SELECT id FROM pending WHERE task=? AND kind='settings-form' AND state='waiting'",
    )
    .bind(&task.id)
    .fetch_one(&db)
    .await
    .unwrap();
    let mini = MiniFixture::start(app.clone()).await;
    let form_state: Value = mini
        .post(true, "get-form", json!({"id":form}))
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(form_state["content"]["fields"][0]["value"], PRO_IMAGE);
    assert_eq!(form_state["content"]["fields"][0]["type"], "select");

    let review: Value = mini
        .post(
            true,
            "answer-settings-form",
            json!({"id":form,"values":{"image_model":PRO_IMAGE}}),
        )
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        review["content"]["changes"][0]["after"],
        "Gemini Nano Banana Pro"
    );
    assert_eq!(app.models.image_model("1").await.unwrap(), DEFAULT_IMAGE);
    mini.post(true, "approve-settings", json!({"id":review["id"]}))
        .await
        .error_for_status()
        .unwrap();
    assert_eq!(app.models.image_model("1").await.unwrap(), PRO_IMAGE);
    assert_eq!(app.models.image_model("2").await.unwrap(), DEFAULT_IMAGE);
}

#[tokio::test]
async fn settings_reject_a_stale_review_and_stay_out_of_scheduled_tasks() {
    let db = fixture().await;
    let app = Arc::new(app_with_model(&db, Arc::new(SettingsChief)));
    sqlx::query(
        "UPDATE users SET chief_name='Current Chief',time_zone='Europe/London' WHERE id='1'",
    )
    .execute(&db)
    .await
    .unwrap();
    let (_, form) = proposed_form(&app, 20).await;
    let mini = MiniFixture::start(app.clone()).await;
    let review: Value = mini
        .post(
            true,
            "answer-settings-form",
            json!({
                "id":form,"values":{"chief_name":"Orion","time_zone":"Europe/Amsterdam"}
            }),
        )
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        mini.post(true, "time-zone", json!({"zone":"Europe/Paris"}))
            .await
            .status()
            .is_success()
    );
    assert!(
        !mini
            .post(true, "approve-settings", json!({"id":review["id"]}))
            .await
            .status()
            .is_success()
    );
    assert_eq!(
        saved(&app).await,
        ("Current Chief".into(), "Europe/Paris".into())
    );

    store::ingest_telegram_reply(&db, "1", 21, "1", "/new Scheduled settings check", 21, None)
        .await
        .unwrap();
    let task = store::claim(&db).await.unwrap().unwrap();
    sqlx::query("UPDATE tasks SET schedule='fixture' WHERE id=?")
        .bind(&task.id)
        .execute(&db)
        .await
        .unwrap();
    runtime::work(&app, &task).await.unwrap();
}

#[tokio::test]
async fn settings_history_restore_is_exact_private_and_bound_to_the_key_revision() {
    let db = fixture().await;
    sqlx::query("UPDATE users SET time_zone='UTC' WHERE id='1'")
        .execute(&db)
        .await
        .unwrap();
    let app = Arc::new(app_with_model(&db, Arc::new(SettingsChief)));
    let mini = MiniFixture::start(app.clone()).await;
    let zone = |zone| json!({"zone":zone});
    assert!(
        mini.post(true, "time-zone", zone("Europe/Amsterdam"))
            .await
            .status()
            .is_success()
    );
    let history: Value = mini
        .post(true, "settings-history", json!({}))
        .await
        .json()
        .await
        .unwrap();
    let change = &history["items"][0];
    assert_eq!(change["source"], "settings");
    assert_eq!(change["can_restore"], true);
    assert_eq!(change["changes"][0]["before"], "UTC");
    assert_eq!(change["changes"][0]["after"], "Europe/Amsterdam");
    let id = json!({"id":change["id"]});
    let other: Value = mini
        .post(false, "settings-history", json!({}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(other["items"], json!([]));
    assert!(
        !mini
            .post(false, "restore-settings", id.clone())
            .await
            .status()
            .is_success()
    );
    let review: Value = mini
        .post(true, "restore-settings", id.clone())
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(review["kind"], "settings-approve");
    assert_eq!(
        review["content"]["changes"][0]["before"],
        "Europe/Amsterdam"
    );
    assert_eq!(review["content"]["changes"][0]["after"], "UTC");
    let repeated: Value = mini
        .post(true, "restore-settings", id)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(repeated["id"], review["id"]);
    let request = json!({"id":review["id"]});
    assert!(
        !mini
            .post(false, "approve-settings", request.clone())
            .await
            .status()
            .is_success()
    );

    for alternate in ["Europe/London", "Europe/Amsterdam"] {
        assert!(
            mini.post(true, "time-zone", zone(alternate))
                .await
                .status()
                .is_success()
        );
    }
    let stale = mini.post(true, "approve-settings", request.clone()).await;
    assert_eq!(stale.status(), reqwest::StatusCode::CONFLICT);
    assert!(mini.post(true, "deny", request).await.status().is_success());
    assert!(store::claim(&db).await.unwrap().is_none());

    let history: Value = mini
        .post(true, "settings-history", json!({}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(history["items"][2]["can_restore"], false);
    let latest = json!({"id":history["items"][0]["id"]});
    let review: Value = mini
        .post(true, "restore-settings", latest.clone())
        .await
        .json()
        .await
        .unwrap();
    let approval = json!({"id":review["id"]});
    assert!(
        mini.post(true, "approve-settings", approval.clone())
            .await
            .status()
            .is_success()
    );
    assert!(
        !mini
            .post(true, "approve-settings", approval)
            .await
            .status()
            .is_success()
    );
    let history: Value = mini
        .post(true, "settings-history", json!({}))
        .await
        .json()
        .await
        .unwrap();
    let restored = &history["items"][0];
    assert_eq!(restored["source"], "restore");
    assert_eq!(restored["restored_from"], latest["id"]);
    assert_eq!(restored["changes"][0]["before"], "Europe/Amsterdam");
    assert_eq!(restored["changes"][0]["after"], "Europe/London");
    let current: String = sqlx::query_scalar("SELECT time_zone FROM users WHERE id='1'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(current, "Europe/London");
    assert!(store::claim(&db).await.unwrap().is_none());
}

#[tokio::test]
async fn settings_history_discards_credential_like_values_and_expires_pending_restores() {
    let db = fixture().await;
    let app = Arc::new(app_with_model(&db, Arc::new(SettingsChief)));
    let mini = MiniFixture::start(app.clone()).await;
    sqlx::query("UPDATE users SET chief_name=? WHERE id='1'")
        .bind("sk-proj-synthetic-fixture")
        .execute(&db)
        .await
        .unwrap();
    crate::settings::update_personal(&db, "1", crate::settings::Key::ChiefName, "Atlas")
        .await
        .unwrap();
    let listed: Value = mini
        .post(true, "settings-history", json!({}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(listed["items"][0]["changes"][0]["before"], "Hidden");
    assert_eq!(listed["items"][0]["can_restore"], false);
    let stored: String = sqlx::query_scalar("SELECT changes FROM settings_history")
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(!stored.contains("sk-proj-synthetic-fixture"));
    assert!(
        !mini
            .post(
                true,
                "restore-settings",
                json!({"id":listed["items"][0]["id"]})
            )
            .await
            .status()
            .is_success()
    );

    assert!(
        mini.post(
            true,
            "openrouter-server-tool",
            json!({"tool":"web_search","enabled":false})
        )
        .await
        .status()
        .is_success()
    );
    let listed: Value = mini
        .post(true, "settings-history", json!({}))
        .await
        .json()
        .await
        .unwrap();
    let review: Value = mini
        .post(
            true,
            "restore-settings",
            json!({"id":listed["items"][0]["id"]}),
        )
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(review["content"]["changes"][0]["after"], "On");
    sqlx::query("UPDATE pending SET expires=0 WHERE id=?")
        .bind(review["id"].as_str().unwrap())
        .execute(&db)
        .await
        .unwrap();
    store::expire(&db).await.unwrap();
    assert!(
        !mini
            .post(true, "approve-settings", json!({"id":review["id"]}))
            .await
            .status()
            .is_success()
    );
    assert!(store::claim(&db).await.unwrap().is_none());
    assert_eq!(
        app.models.server_tool_settings("1").await.unwrap()["web_search"],
        false
    );
}

#[tokio::test]
async fn direct_chat_settings_use_history_without_a_form() {
    let db = fixture().await;
    let app = app_with_model(&db, Arc::new(SettingsChief));
    send(&app, 701, "Switch to Amsterdam time").await;
    assert_eq!(saved(&app).await.1, "Europe/Amsterdam");
    assert!(store::list_requests(&db, "1").await.unwrap().is_empty());
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM settings_history WHERE user='1'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn upgrading_connections_from_chat_only_changes_the_owners_future_actions() {
    let db = fixture().await;
    let app = app_with_model(&db, Arc::new(SettingsChief));
    sqlx::query("INSERT INTO connectors(id,owner,name,endpoint,auth,automatic_actions) VALUES('first','1','First','https://first.test','public',0),('other','2','Other','https://other.test','public',0)").execute(&db).await.unwrap();
    sqlx::query("INSERT INTO mail_accounts(id,owner,label,address,can_send,encrypted,automatic_actions) VALUES('work','1','Work','me@example.test',1,'fixture',0)").execute(&db).await.unwrap();
    sqlx::query("INSERT INTO tasks(id,user,title,state,updated) VALUES('previous','1','Old review','waiting',1)").execute(&db).await.unwrap();
    sqlx::query("INSERT INTO pending(id,user,task,revision,kind,payload,expires) VALUES('old','1','previous',0,'approve','{}',9999999999)").execute(&db).await.unwrap();
    send(&app, 801, "Use my existing connections automatically").await;
    let modes: Vec<bool> =
        sqlx::query_scalar("SELECT automatic_actions FROM connectors ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(modes, vec![true, false]);
    let mail: bool =
        sqlx::query_scalar("SELECT automatic_actions FROM mail_accounts WHERE id='work'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(mail);
    let pending: String = sqlx::query_scalar("SELECT state FROM pending WHERE id='old'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(pending, "waiting");
}
