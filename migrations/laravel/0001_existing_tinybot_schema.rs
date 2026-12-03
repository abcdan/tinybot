use laravel::db::AnyConnection;

/// Adopt the existing journal, including checksums and partially upgraded installations.
pub async fn migrate(connection: &AnyConnection) -> laravel::Result<()> {
    let pool = connection.typed::<sqlx::Sqlite>()?.native_pool().await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(())
}
