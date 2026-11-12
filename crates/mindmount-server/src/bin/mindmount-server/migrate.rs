use std::path::PathBuf;

use anyhow::Context;
use clap::Args;
use mindmount_server::config::Config;

use crate::lifecycle;

#[derive(Args)]
pub struct MigrateArgs {
    /// Owner-role connection string. Carries a password, so `--help` never shows its value.
    #[arg(long, env = "MINDMOUNT_MIGRATE_DATABASE_URL", hide_env_values = true)]
    database_url: String,
    /// Also install the abort-incomplete-multipart-uploads lifecycle rule (needs --config).
    #[arg(long, requires = "config")]
    s3_lifecycle: bool,
    #[arg(long, env = "MINDMOUNT_CONFIG")]
    config: Option<PathBuf>,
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
        if self.s3_lifecycle {
            let config = Config::load(self.config.as_deref())?;
            lifecycle::ensure_abort_incomplete_rule(&config.blobs).await?;
            println!(
                "lifecycle rule installed on s3://{}/{}/",
                config.blobs.bucket, config.blobs.prefix
            );
        }
        Ok(())
    }
}
