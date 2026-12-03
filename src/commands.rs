use crate::{backup, channel::ChannelAdapter, proxy, security, siwc};
use laravel::{
    console::{Commands, Console, command},
    container::Inject,
};
use sqlx::SqlitePool;
use std::{path::PathBuf, time::Duration};

pub fn register(commands: &mut Commands) {
    commands
        .add::<serve>()
        .add::<generate_key>()
        .add::<health>()
        .add::<snapshot>()
        .add::<check_backup>()
        .add::<codex>()
        .add::<egress>();
}

/// Start TinyBot after the store has recovered interrupted work and the Telegram adapter is ready.
#[command("serve", long_running)]
async fn serve(
    #[arg(long)] host: Option<String>,
    #[arg(long)] port: Option<u16>,
    app: &laravel::Application,
    _telegram: Inject<dyn ChannelAdapter>,
) -> laravel::Result<()> {
    let host = host.unwrap_or_else(|| app.config().server.host.clone());
    let port = port.unwrap_or(app.config().server.port);
    Ok(app.clone().serve((host.as_str(), port)).await?)
}

/// Generate a TinyBot vault key.
#[command("generate-key")]
async fn generate_key(console: &mut Console) {
    console.line(security::hash(&security::token()));
}

/// Check the local TinyBot HTTP server.
#[command("health")]
async fn health() -> laravel::Result<()> {
    let config = laravel::config();
    let host = match config.server.host.as_str() {
        "0.0.0.0" => "127.0.0.1",
        "::" => "::1",
        host => host,
    };
    let address = std::net::SocketAddr::new(host.parse()?, config.server.port);
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()?
        .get(format!("http://{address}/health"))
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

/// Write a consistent SQLite snapshot.
#[command("backup")]
async fn snapshot(
    path: String,
    db: Inject<SqlitePool>,
    console: &mut Console,
) -> laravel::Result<()> {
    sqlx::query("VACUUM INTO ?")
        .bind(path)
        .execute(&*db)
        .await?;
    console.line("SQLite snapshot written.");
    Ok(())
}

/// Check a SQLite snapshot for integrity and reference errors.
#[command("check-backup")]
async fn check_backup(path: PathBuf, console: &mut Console) -> laravel::Result<()> {
    backup::check(&path).await?;
    console.line("SQLite snapshot passed read-only integrity and reference checks.");
    Ok(())
}

/// Pair a local Codex account with TinyBot.
#[command("codex")]
async fn codex(
    #[arg(value_parser = ["connect"])] action: String,
    origin: String,
) -> laravel::Result<()> {
    debug_assert_eq!(action, "connect");
    Ok(siwc::connect(&origin).await?)
}

/// Serve the isolated browser egress proxy.
#[command("egress", long_running)]
async fn egress() -> laravel::Result<()> {
    Ok(proxy::serve().await?)
}
