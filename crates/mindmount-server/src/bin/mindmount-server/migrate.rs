use anyhow::Context;
use clap::Args;

#[derive(Args)]
pub struct MigrateArgs {
    /// Owner-role connection string. Carries a password, so `--help` never shows its value.
    #[arg(long, env = "MINDMOUNT_MIGRATE_DATABASE_URL", hide_env_values = true)]
    database_url: String,
}

impl MigrateArgs {
    pub async fn run(self) -> anyhow::Result<()> {
        let pool = sqlx::PgPool::connect(&self.database_url)
            .await
            .context("connecting to the migration database")?;
        mindmount_server::db::MIGRATOR
            .run(&pool)
            .await
            .context("applying migrations")?;
        println!("migrations applied");
        Ok(())
    }
}
