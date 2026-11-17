use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, bail};
use clap::{Args, Subcommand};
use mindmount_server::blobs::{BlobStore, build_blob_store};
use mindmount_server::chunks::check::{CheckReport, check_tenant, queue_orphan_ids};
use mindmount_server::config::Config;
use mindmount_server::db::Db;
use mindmount_server::jobs::list_tenants;
use mindmount_server::store::ids::TenantId;
use serde_json::json;
use uuid::Uuid;

/// Exit status when a finding was reported.
const FOUND: u8 = 1;
/// Exit status when the check could not run, for a tenant or at all.
const FAILED: u8 = 2;

#[derive(Subcommand)]
pub enum ChunksCommand {
    /// Report orphan chunk objects and missing chunks.
    ///
    /// For each tenant, lists its chunk objects and checks them against its files, versions,
    /// pending uploads and delete queue. An orphan is an object nothing holds, pending or
    /// queued; a missing chunk is one a file or a version holds whose object is gone. Prints
    /// one JSON line per finding, then a summary line.
    ///
    /// Only --queue-orphans changes anything, and it only queues: the delete worker deletes
    /// an object after the usual grace, once its own check finds that nothing holds it. The
    /// missing report never changes anything.
    ///
    /// The summary counts the tenants checked successfully (`tenants`), the chunk objects
    /// listed, the orphans, the missing findings (one per file or version that holds a missing
    /// chunk) and the orphans queued. Logs go to stderr.
    ///
    /// Exit status: 0 when nothing is found, 1 when anything is reported, 2 when the check
    /// failed for a tenant or at all (the error goes to stderr). The findings of a tenant are
    /// printed before its orphans are queued, so a failed queueing loses none.
    Check(CheckArgs),
}

#[derive(Args)]
pub struct CheckArgs {
    #[arg(long, env = "MINDMOUNT_CONFIG")]
    config: Option<PathBuf>,
    /// Check only this tenant, by its database id: the uuid in `{prefix}/tenants/{id}/chunks/`
    /// and in `tenants.id`, not the external tenant name that `token --tenant` takes.
    #[arg(long)]
    tenant: Option<Uuid>,
    /// Queue the orphans found for deletion; nothing is deleted now.
    #[arg(long)]
    queue_orphans: bool,
}

impl ChunksCommand {
    pub async fn run(self) -> ExitCode {
        match self {
            Self::Check(args) => args.run().await,
        }
    }
}

/// The totals of a run, the summary line.
#[derive(Default)]
struct Totals {
    /// Tenants checked successfully.
    tenants: usize,
    listed: usize,
    orphans: usize,
    /// Missing findings: one per row that holds a missing chunk.
    missing: usize,
    /// Orphans queued (`--queue-orphans`).
    queued: usize,
}

impl CheckArgs {
    async fn run(self) -> ExitCode {
        let queue_orphans = self.queue_orphans;
        let (db, blobs, prefix, tenants) = match self.connect().await {
            Ok(connected) => connected,
            Err(error) => {
                eprintln!("Error: {error:?}");
                return ExitCode::from(FAILED);
            }
        };
        let mut totals = Totals::default();
        let mut failed = false;
        for tenant in tenants {
            let report = match check_tenant(&db, blobs.as_ref(), &prefix, tenant, false).await {
                Ok(report) => report,
                Err(error) => {
                    eprintln!("Error: tenant {tenant}: {}", error.report());
                    failed = true;
                    continue;
                }
            };
            print_findings(tenant, &report, &mut totals);
            if !queue_orphans {
                continue;
            }
            match queue_orphan_ids(&db, tenant, &report.orphans).await {
                Ok(()) => totals.queued += report.orphans.len(),
                Err(error) => {
                    eprintln!(
                        "Error: tenant {tenant}: queueing its orphans: {}",
                        error.report()
                    );
                    failed = true;
                }
            }
        }
        println!(
            "{}",
            json!({
                "tenants": totals.tenants,
                "listed": totals.listed,
                "orphans": totals.orphans,
                "missing": totals.missing,
                "queued": totals.queued,
            })
        );
        if failed {
            ExitCode::from(FAILED)
        } else if totals.orphans + totals.missing > 0 {
            ExitCode::from(FOUND)
        } else {
            ExitCode::SUCCESS
        }
    }

    /// The server's database (as the app role, under row-level security) and object storage,
    /// and the tenants to check.
    async fn connect(
        &self,
    ) -> anyhow::Result<(Db, std::sync::Arc<dyn BlobStore>, String, Vec<TenantId>)> {
        let config = Config::load(self.config.as_deref())?;
        let db = Db::connect(
            &config.database_url,
            config.limits.database.db_max_connections,
        )
        .await
        .context("connecting to the database")?;
        let blobs = build_blob_store(&config.blobs).context("configuring object storage")?;
        let all = list_tenants(&db)
            .await
            .map_err(|error| anyhow::anyhow!(error.report()))?;
        let tenants = match self.tenant.map(TenantId::new) {
            None => all,
            Some(only) if all.contains(&only) => vec![only],
            Some(only) => bail!("no tenant has the id {only}"),
        };
        Ok((db, blobs, config.blobs.prefix, tenants))
    }
}

fn print_findings(tenant: TenantId, report: &CheckReport, totals: &mut Totals) {
    let tenant = tenant.to_string();
    for chunk in &report.orphans {
        println!(
            "{}",
            json!({ "tenant": tenant, "kind": "orphan", "chunk": chunk, "holder": null })
        );
    }
    for missing in &report.missing {
        println!(
            "{}",
            json!({
                "tenant": tenant,
                "kind": "missing",
                "chunk": missing.chunk,
                "holder": missing.holder,
            })
        );
    }
    totals.tenants += 1;
    totals.listed += report.listed;
    totals.orphans += report.orphans.len();
    totals.missing += report.missing.len();
}
