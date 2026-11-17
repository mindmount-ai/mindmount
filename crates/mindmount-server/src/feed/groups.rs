//! The reads a check needs for its (tenant, caller) groups, all in one call
//! (`mindmount_feed_groups`, migrations `0010_change_feed.sql` and, as it is now,
//! `0011_chunked_storage.sql`): each group's readable carriers and the stat of its paths. One round trip per check, whatever the number of groups (the
//! spec's scale-up step 1), where one call per statement per group cost about 3 round trips
//! and a custom plan each.
//!
//! Security: the function runs with the caller's rights (it is not `SECURITY DEFINER`). For
//! each group it sets the tenant transaction-locally, exactly as `scope_to_tenant` does before
//! today's per-tenant statements, and runs the same two statements those calls ran, under
//! row-level security. It has the same rights as those calls and opens no new way past
//! row-level security. It puts back the tenant setting it found when it ends, and the check's
//! transaction always ends with a rollback, so no tenant setting reaches the pooled connection.

use std::time::{Duration, Instant};

use mindmount_proto::ids::CarrierId;
use mindmount_proto::path::FsPath;
use sqlx::PgConnection;
use sqlx::Row;
use sqlx::postgres::PgRow;

use crate::auth::Caller;
use crate::error::{AppResult, DbContext};
use crate::feed::rows::CHECK_SAVEPOINT;
use crate::store::access::{CarrierIds, Readable, readable_carriers_sql};
use crate::store::ids::TenantId;
use crate::store::stat::{FEED_STAT_SQL, StatInputs, StatRows};
use crate::telemetry;

/// The function's variables that stand for `FEED_STAT_SQL`'s parameters `$1` to `$8`.
const STAT_VARIABLES: [&str; 8] = [
    "g_tenant",
    "g_chain",
    "g_principal",
    "g_groups",
    "g_targets",
    "g_lo",
    "g_hi",
    "g_bypass",
];
/// The function's variables that stand for `readable_carriers_sql`'s `$1` to `$3`.
const CARRIER_VARIABLES: [&str; 3] = ["g_tenant", "g_principal", "g_groups"];

/// The `part` of a row the function returns.
const PART_CARRIERS: &str = "carriers";
const PART_STAT: &str = "stat";
const PART_FAILED: &str = "failed";

/// `sql` with each parameter `$n` replaced by `names[n - 1]`.
pub fn with_variables(sql: &str, names: &[&str]) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let digits: String = rest[at + 1..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        match digits
            .parse::<usize>()
            .ok()
            .and_then(|n| names.get(n.wrapping_sub(1)))
        {
            Some(name) => out.push_str(name),
            None => out.push_str(&rest[at..=at + digits.len()]),
        }
        rest = &rest[at + 1 + digits.len()..];
    }
    out.push_str(rest);
    out
}

/// The stat statement as the function runs it; the migration holds this text.
pub fn group_stat_sql() -> String {
    with_variables(&FEED_STAT_SQL, &STAT_VARIABLES)
}

/// The readable-carriers statement as the function runs it; the migration holds this text.
pub fn group_carriers_sql() -> String {
    with_variables(&readable_carriers_sql(), &CARRIER_VARIABLES)
}

/// One group's ask: its paths' stats, and its readable carriers.
pub struct GroupAsk<'a> {
    pub tenant: TenantId,
    pub caller: &'a Caller,
    pub paths: Vec<FsPath>,
}

impl GroupAsk<'_> {
    /// Whether the carriers need a read: not for a caller that bypasses the ACL or cannot
    /// read (`readable_carrier_ids` reads none for them either).
    fn reads_carriers(&self) -> bool {
        !self.caller.bypasses_acl() && self.caller.scopes.read
    }

    /// The group as the function reads it: one JSON document. A value Postgres cannot take
    /// (a NUL in a group name, from a token's claim) fails this group alone, inside the
    /// function's per-group block.
    fn document(&self) -> String {
        let inputs = StatInputs::of(&self.paths);
        serde_json::json!({
            "tenant": self.tenant.to_string(),
            "principal": self.caller.principal,
            "groups": self.caller.groups,
            "bypass": self.caller.bypasses_acl(),
            "carriers": self.reads_carriers(),
            "chain": inputs.chain,
            "targets": inputs.targets,
            "lo": inputs.below_lo,
            "hi": inputs.below_hi,
        })
        .to_string()
    }
}

/// What the call read for one group.
pub enum GroupRead {
    Read {
        readable: Readable,
        loaded: StatRows,
    },
    /// The group's statements failed; `sqlstate` is the error's kind. The other groups are
    /// unaffected.
    Failed { sqlstate: String },
}

/// More groups than this failing on their own in the retry means the database is slow for
/// everyone, not one tenant: the check fails as a whole, and every connection starts over
/// after repeated failures, as before the retry. Each of them may have spent the whole
/// statement timeout.
const MAX_GROUPS_FAILED_IN_RETRY: usize = 3;
/// The retry stops starting new calls after this, and the check fails as a whole: a check
/// that takes longer delays every tenant's lines more than a start-over would. A call already
/// started runs on, so the worst case is the first timeout, this, and one more statement
/// timeout (`feed.check_statement_timeout_ms`): about 5 s at the 1 s default, where this is
/// about three statement timeouts.
const RETRY_TIME_LIMIT: Duration = Duration::from_secs(3);

/// The reads of every group in `asks`, in order, in one statement on `conn` (the check's
/// transaction). An error in one group's statements fails that group only, inside the call.
///
/// A statement timeout (or another error that aborts the whole call: Postgres cannot catch a
/// cancelled statement inside the call) would fail the check for every tenant on the instance.
/// So the call is rolled back to the check's savepoint (`rows::CHECK_SAVEPOINT`; same
/// snapshot), and each group is read again in its own call: only the groups that fail again
/// fail, and the others get their lines. A normal check pays nothing for this. With one group
/// there is nothing to retry: it failed. Past `MAX_GROUPS_FAILED_IN_RETRY` failures, or once
/// `RETRY_TIME_LIMIT` passed (no new call starts then), the first error fails the check, as
/// without the retry.
pub async fn read_groups(
    conn: &mut PgConnection,
    asks: &[GroupAsk<'_>],
) -> AppResult<Vec<GroupRead>> {
    if asks.is_empty() {
        return Ok(Vec::new());
    }
    let documents: Vec<String> = asks.iter().map(GroupAsk::document).collect();
    let reads = match call(conn, &documents).await {
        Ok(rows) => split(asks, rows)?,
        Err(error) if error.as_database_error().is_some() => {
            retry_each(conn, asks, &documents, error).await?
        }
        Err(error) => return Err(error).db("read feed groups"),
    };
    for read in &reads {
        if let GroupRead::Failed { sqlstate } = read {
            let failure = if sqlstate == STATEMENT_TIMEOUT_SQLSTATE {
                telemetry::FeedCheckFailure::Timeout
            } else {
                telemetry::FeedCheckFailure::Error
            };
            telemetry::count_feed_group_failure(failure);
        }
    }
    Ok(reads)
}

/// SQLSTATE `query_canceled`: the statement ran past `statement_timeout`.
const STATEMENT_TIMEOUT_SQLSTATE: &str = "57014";

async fn call(conn: &mut PgConnection, documents: &[String]) -> Result<Vec<PgRow>, sqlx::Error> {
    telemetry::count_feed_statements(1);
    sqlx::query("SELECT * FROM mindmount_feed_groups($1)")
        .bind(documents)
        .fetch_all(&mut *conn)
        .await
}

/// After the batched call failed with `error`: each group in its own call, on the check's
/// snapshot, starting no new call after `RETRY_TIME_LIMIT`.
async fn retry_each(
    conn: &mut PgConnection,
    asks: &[GroupAsk<'_>],
    documents: &[String],
    error: sqlx::Error,
) -> AppResult<Vec<GroupRead>> {
    let started = Instant::now();
    roll_back_to_check_savepoint(conn).await?;
    if let [_] = asks {
        return Ok(vec![failed_read(&error)]);
    }
    let mut reads = Vec::with_capacity(asks.len());
    let mut failed = 0;
    for (ask, document) in asks.iter().zip(documents) {
        if started.elapsed() > RETRY_TIME_LIMIT {
            return Err(error).db("read feed groups");
        }
        match call(conn, std::slice::from_ref(document)).await {
            Ok(rows) => reads.push(group_read(ask, rows)?),
            Err(group_error) if group_error.as_database_error().is_some() => {
                failed += 1;
                if failed > MAX_GROUPS_FAILED_IN_RETRY {
                    return Err(error).db("read feed groups");
                }
                roll_back_to_check_savepoint(conn).await?;
                reads.push(failed_read(&group_error));
            }
            Err(group_error) => return Err(group_error).db("read feed groups"),
        }
    }
    Ok(reads)
}

fn failed_read(error: &sqlx::Error) -> GroupRead {
    let sqlstate = error
        .as_database_error()
        .and_then(|error| error.code())
        .map(|code| code.into_owned())
        .unwrap_or_default();
    GroupRead::Failed { sqlstate }
}

async fn roll_back_to_check_savepoint(conn: &mut PgConnection) -> AppResult<()> {
    telemetry::count_feed_statements(1);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "ROLLBACK TO SAVEPOINT {CHECK_SAVEPOINT}"
    )))
    .execute(&mut *conn)
    .await
    .db("read feed groups")?;
    Ok(())
}

/// The call's rows, by group, as each group's read.
fn split(asks: &[GroupAsk<'_>], rows: Vec<PgRow>) -> AppResult<Vec<GroupRead>> {
    let mut by_group: Vec<Vec<PgRow>> = asks.iter().map(|_| Vec::new()).collect();
    for row in rows {
        let group: i32 = row.try_get("grp").db("read feed groups")?;
        let slot = usize::try_from(group)
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|n| by_group.get_mut(n));
        match slot {
            Some(rows) => rows.push(row),
            None => return Err(sqlx::Error::RowNotFound).db("read feed groups"),
        }
    }
    asks.iter()
        .zip(by_group)
        .map(|(ask, rows)| group_read(ask, rows))
        .collect()
}

fn group_read(ask: &GroupAsk<'_>, rows: Vec<PgRow>) -> AppResult<GroupRead> {
    let mut carriers: Option<Vec<uuid::Uuid>> = None;
    let mut stat_rows: Vec<PgRow> = Vec::new();
    for row in rows {
        let part: String = row.try_get("part").db("read feed groups")?;
        match part.as_str() {
            PART_FAILED => {
                let sqlstate: Option<String> = row.try_get("failure").db("read feed groups")?;
                return Ok(GroupRead::Failed {
                    sqlstate: sqlstate.unwrap_or_default(),
                });
            }
            PART_CARRIERS => carriers = row.try_get("carriers").db("read feed groups")?,
            PART_STAT => stat_rows.push(row),
            _ => {}
        }
    }
    let readable = if ask.caller.bypasses_acl() {
        Readable::All
    } else {
        let ids = carriers.unwrap_or_default().into_iter().map(CarrierId::new);
        Readable::Only(CarrierIds::from(ids.collect::<Vec<_>>()))
    };
    let loaded = StatRows::decode(&stat_rows, ask.caller, ask.paths.len())?;
    Ok(GroupRead::Read { readable, loaded })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameters_become_the_named_variables_and_nothing_else_changes() {
        let names = ["a", "b"];
        assert_eq!(
            with_variables("x = $1 AND y = ANY($2::text[]) AND z = $3 AND '$'", &names),
            "x = a AND y = ANY(b::text[]) AND z = $3 AND '$'"
        );
        assert_eq!(with_variables("$10 $1", &names), "$10 a");
    }

    #[test]
    fn the_function_runs_the_statements_of_the_per_tenant_calls() {
        // `mindmount_feed_nodes` runs the node facts statement, as 0010 created it; 0011
        // re-created `mindmount_feed_groups`, which runs the stat and carriers statements.
        const NODE_FACTS_MIGRATION: &str =
            include_str!("../../../../migrations/0010_change_feed.sql");
        const GROUPS_MIGRATION: &str =
            include_str!("../../../../migrations/0011_chunked_storage.sql");
        assert!(
            GROUPS_MIGRATION.contains(&group_stat_sql()),
            "the migration's stat statement must be FEED_STAT_SQL:\n{}",
            group_stat_sql()
        );
        let node_facts = with_variables(
            crate::feed::rows::NODE_FACTS_SQL,
            &crate::feed::rows::NODE_FACTS_VARIABLES,
        );
        assert!(
            NODE_FACTS_MIGRATION.contains(&node_facts),
            "the migration's node facts statement must be NODE_FACTS_SQL:\n{node_facts}"
        );
        // A large group's statements run with custom plans, as dynamic SQL of the same texts.
        assert!(
            GROUPS_MIGRATION.contains(FEED_STAT_SQL.as_str()),
            "the migration's custom-plan stat statement must be FEED_STAT_SQL"
        );
        assert!(
            NODE_FACTS_MIGRATION.contains(crate::feed::rows::NODE_FACTS_SQL),
            "the migration's custom-plan node facts statement must be NODE_FACTS_SQL"
        );
        assert!(
            GROUPS_MIGRATION.contains(&group_carriers_sql()),
            "the migration's carriers statement must be readable_carriers_sql:\n{}",
            group_carriers_sql()
        );
    }
}
