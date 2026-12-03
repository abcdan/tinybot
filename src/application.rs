use crate::{
    channel, forms, mail, mcp, model, net, runtime, schedules, security, store, web, workers,
};
use anyhow::{Context, Result, ensure};
use laravel::{
    Application,
    container::{Inject, Registrar},
    foundation::{ApplicationBuilder, Host},
    time::ToSpan,
};
use sqlx::SqlitePool;
use std::{env, net::SocketAddr, path::Path, sync::Arc};
use tokio::sync::Notify;

pub struct App {
    pub(crate) db: SqlitePool,
    pub(crate) task_ready: Notify,
    pub(crate) delivery_ready: Notify,
    pub(crate) vault: security::Vault,
    pub(crate) token: String,
    pub(crate) origin: String,
    pub(crate) anything_mcp_origin: Option<String>,
    pub(crate) operator: String,
    pub(crate) models: model::Models,
    pub(crate) mcp: mcp::Mcp,
    pub(crate) forms: forms::Forms,
    pub(crate) workers: workers::Workers,
    pub(crate) tools: Vec<Box<dyn runtime::Tool>>,
}

impl App {
    pub(crate) fn wake_queues(&self) {
        self.task_ready.notify_one();
        self.delivery_ready.notify_one();
    }
}

fn secret(name: &str) -> Result<String> {
    if let Ok(file) = env::var(format!("{name}_FILE")) {
        return Ok(std::fs::read_to_string(file)
            .with_context(|| format!("read {name}_FILE"))?
            .trim()
            .to_string());
    }
    Ok(env::var(name)
        .with_context(|| format!("set {name} or {name}_FILE"))?
        .trim()
        .to_string())
}

async fn initialize(db: SqlitePool) -> Result<App> {
    let origin = net::https(&env::var("TINYBOT_ORIGIN").context("set TINYBOT_ORIGIN")?)?;
    ensure!(
        origin.path() == "/" && origin.query().is_none(),
        "TINYBOT_ORIGIN must contain only an HTTPS origin"
    );
    let origin_string = origin.origin().ascii_serialization();
    let anything_mcp_origin = env::var("TINYBOT_ANYTHINGMCP_ORIGIN")
        .ok()
        .filter(|value| !value.is_empty())
        .map(|value| -> Result<String> {
            let url = net::https(&value).context("invalid TINYBOT_ANYTHINGMCP_ORIGIN")?;
            ensure!(
                url.path() == "/" && url.query().is_none(),
                "TINYBOT_ANYTHINGMCP_ORIGIN must contain only an HTTPS origin"
            );
            Ok(url.origin().ascii_serialization())
        })
        .transpose()?;
    let token = secret("TELEGRAM_BOT_TOKEN")?;
    ensure!(
        token.len() >= 15
            && token.len() <= 150
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-:".contains(&b)),
        "invalid Telegram bot token"
    );
    let operator = env::var("TELEGRAM_OPERATOR_ID").context("set TELEGRAM_OPERATOR_ID")?;
    ensure!(
        operator
            .parse::<u64>()
            .is_ok_and(|id| id > 0 && id <= i64::MAX as u64)
            && !operator.starts_with('+')
            && !operator.starts_with('0'),
        "TELEGRAM_OPERATOR_ID must be the numeric Telegram user ID"
    );
    let vault = security::Vault::new(&secret("TINYBOT_ENCRYPTION_KEY")?)?;
    store::seed(&db, &operator).await?;
    store::recover(&db).await?;
    let review_model = env::var("TINYBOT_REVIEW_MODEL")
        .ok()
        .filter(|m| !m.is_empty());
    let review_key = secret("TINYBOT_REVIEW_OPENROUTER_KEY")
        .ok()
        .filter(|m| !m.is_empty());
    let inception_key = secret("TINYBOT_INCEPTION_API_KEY").ok();
    Ok(App {
        db: db.clone(),
        task_ready: Notify::new(),
        delivery_ready: Notify::new(),
        vault: vault.clone(),
        token: token.clone(),
        origin: origin_string.clone(),
        anything_mcp_origin,
        operator: operator.clone(),
        models: model::Models::new(
            db.clone(),
            vault.clone(),
            env::var("TINYBOT_CODEX_BIN").unwrap_or_else(|_| "codex".into()),
            review_model,
            review_key,
        )
        .with_progress_mercury_key(inception_key),
        mcp: mcp::Mcp::new(db.clone(), vault, origin),
        forms: forms::Forms::default(),
        workers: workers::Workers {
            browser: env::var("TINYBOT_BROWSER_SOCKET")
                .unwrap_or_else(|_| "/browser/browser.sock".into()),
            python: env::var("TINYBOT_PYTHON_SOCKET")
                .unwrap_or_else(|_| "/sandbox/sandbox.sock".into()),
        },
        tools: runtime::tools(),
    })
}

pub fn configure() -> Result<ApplicationBuilder> {
    let settings = laravel::config::Env::from_process();
    let origin: String = settings
        .get("TINYBOT_ORIGIN")
        .unwrap_or_else(|| "http://localhost".into());
    let listen: SocketAddr = settings
        .get::<String>("TINYBOT_LISTEN")
        .unwrap_or_else(|| "0.0.0.0:8080".into())
        .parse()
        .context("invalid TINYBOT_LISTEN")?;
    Ok(builder(&origin)?
        .replace_env(settings)
        .with_env("SERVER_HOST", listen.ip().to_string())
        .with_env("SERVER_PORT", listen.port().to_string()))
}

pub(crate) fn builder(origin: &str) -> Result<ApplicationBuilder> {
    let origin_url = url::Url::parse(origin)?;
    let host = origin_url
        .host_str()
        .context("missing TinyBot host")?
        .to_owned();
    let builder = Application::configure()
        .with_env("APP_URL", origin)
        .with_config(|config, env| {
            let path: String = env
                .get("TINYBOT_DB")
                .unwrap_or_else(|| "/data/tinybot.sqlite".into());
            config.database.default = "sqlite".into();
            config.database.add_connection(
                "sqlite",
                laravel::config::database::ConnectionConfig::sqlite(store::options(Path::new(
                    &path,
                )))
                .max_connections(8),
            );
        })
        .with_migrations(laravel::db::migrations!("migrations/laravel"))
        .with_services(register)
        .with_commands(|commands, _| crate::commands::register(commands))
        .with_ticks(|ticks, _| {
            ticks
                .every(15.seconds(), |app: Inject<App>| async move {
                    mail::poll(&app).await
                })
                .name("imap:poll")
                .immediately()
                .when(Host::is_server);
            ticks
                .every(5.seconds(), |app: Inject<App>| async move {
                    if schedules::dispatch(&app.db, security::now()).await? {
                        app.wake_queues();
                    }
                    Ok(())
                })
                .name("routines:dispatch")
                .immediately()
                .when(Host::is_server);
            channel::register_workers(ticks);
            runtime::register_workers(ticks);
        });
    Ok(web::configure(builder, host))
}

fn register(services: &mut Registrar) {
    services.singleton(|container| async move {
        let migrations = container.resolve::<laravel::db::Migrations>().await?;
        let connection = laravel::db::default_connection()?;
        laravel_database::db::migrations::Migrator {
            connection: connection.clone(),
            migrations: &migrations,
        }
        .migrate(|name| tracing::info!(migration = name, "applying database migration"))
        .await?;
        connection.typed::<sqlx::Sqlite>()?.native_pool().await
    });
    services.singleton(|container| async move {
        let db = container.resolve::<SqlitePool>().await?;
        Ok(initialize((*db).clone()).await?)
    });
    services.singleton_as(|container| async move {
        let app = container.resolve::<App>().await?;
        Ok(Arc::new(channel::Telegram::new(
            app.token.clone(),
            app.origin.clone(),
        )?) as Arc<dyn channel::ChannelAdapter>)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::testing::MakesConsoleRequests;

    #[tokio::test]
    async fn repeated_laravel_boots_adopt_the_existing_journal_and_keep_pending_work() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("existing.sqlite");
        let legacy = store::open(&path).await.unwrap();
        store::seed(&legacy, "42").await.unwrap();
        sqlx::query("INSERT INTO tasks(id,user,title,state,revision,updated) VALUES('waiting','42','Fixture','waiting',7,0)")
            .execute(&legacy).await.unwrap();
        sqlx::query("INSERT INTO pending(id,user,task,revision,kind,payload,state,expires) VALUES('approval','42','waiting',7,'approve','{}','waiting',9999999999)")
            .execute(&legacy).await.unwrap();
        sqlx::query("INSERT INTO outbox(user,task,body) VALUES('42','waiting','Fixture message')")
            .execute(&legacy)
            .await
            .unwrap();
        let journal: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT version,checksum FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&legacy)
                .await
                .unwrap();
        legacy.close().await;

        for _ in 0..2 {
            let application = builder("https://bot.example")
                .unwrap()
                .with_env("TINYBOT_DB", path.to_str().unwrap())
                .create();
            application
                .command("migrate --force")
                .await
                .assert_successful();
            let db = application.resolve::<SqlitePool>().await;
            let stored: Vec<(i64, Vec<u8>)> =
                sqlx::query_as("SELECT version,checksum FROM _sqlx_migrations ORDER BY version")
                    .fetch_all(&*db)
                    .await
                    .unwrap();
            assert_eq!(stored, journal);
            let record: (i64, String, String, i64) = sqlx::query_as(
                "SELECT t.revision,p.state,o.state,(SELECT COUNT(*) FROM migrations)
                 FROM tasks t JOIN pending p ON p.task=t.id AND p.revision=t.revision JOIN outbox o ON o.task=t.id WHERE t.id='waiting'"
            ).fetch_one(&*db).await.unwrap();
            assert_eq!(record, (7, "waiting".into(), "queued".into(), 1));
            db.close().await;
        }
    }
}
