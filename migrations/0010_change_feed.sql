-- The change feed's cursor: the transaction that wrote each change, so a check reads the rows
-- that became visible between two snapshots (`pg_snapshot`), as PgQ reads. Every row of one
-- transaction has the same top-level id, savepoints included. No backfill: no live installs.

ALTER TABLE changes ADD COLUMN xid xid8 NOT NULL DEFAULT pg_current_xact_id();
-- The check, across tenants: one range probe per partition.
CREATE INDEX changes_xid ON changes (xid);
-- A catch-up, one tenant: through `changes_xid` it would count other tenants' rows against
-- its rows-read limit.
CREATE INDEX changes_tenant_xid ON changes (tenant_id, xid);

-- The feed check's only way past row-level security: routing columns of the rows that became
-- visible since `since`, for every tenant. Called by name from the check task only. It runs
-- as its owner, the table owner, which row-level security does not apply to; `search_path`
-- is fixed with `pg_temp` last and every name is schema-qualified, so a caller's objects
-- cannot stand in for these. The parameter is a `pg_snapshot`, so a malformed cursor fails
-- at the cast, before the function runs. The statement is static: no SQL is built from text.
--
-- A row is not visible in `since` when its transaction started at or after `since`'s xmax,
-- or was in progress then (PgQ's read). The two arms are a `UNION ALL`, so each probes
-- `changes_xid` in every partition: the new range, and one lookup per transaction that was
-- in progress. A row that is not committed yet is not visible to the caller's snapshot, so
-- a later call reads it, once.
--
-- How it is planned, which `query_plans` checks:
-- - The statement is prepared once per connection and runs as a generic plan
--   (`plan_cache_mode`): a custom plan per call cost more to plan than to run (about 13 ms
--   against 3 ms with 32 partitions).
-- - No parallel workers: starting them cost about 30 ms a call, for a read that usually
--   finds nothing.
-- - Not knowing `since`, the planner estimates an open range at a third of each partition.
--   `xid < pg_snapshot_xmax(pg_current_snapshot())` closes it and changes no answer (a later
--   transaction is not visible to the caller anyway), so each partition is read by index.
-- - `changes` and `nodes` share the hash partitioning on `tenant_id`, so the node lookup is
--   joined partition by partition (`enable_partitionwise_join`), and only as a nested loop:
--   one primary-key probe of the same partition per row. A hash or merge join would read a
--   whole `nodes` partition whenever the plan's row estimate is high, which it is for the
--   in-progress arm, estimated from the typical rows per transaction.
CREATE FUNCTION mindmount_feed_rows(since pg_snapshot)
RETURNS TABLE (tenant_id uuid, op text, path text, old_path text, node_id uuid,
               acl_node_id uuid, old_acl_node_id uuid, node_acl_node_id uuid, is_link boolean)
LANGUAGE plpgsql STABLE SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
SET enable_partitionwise_join = on
SET enable_hashjoin = off
SET enable_mergejoin = off
SET max_parallel_workers_per_gather = 0
SET plan_cache_mode = force_generic_plan
AS $$
BEGIN
RETURN QUERY
SELECT c.tenant_id, c.op, c.path, c.old_path, c.node_id, c.acl_node_id, c.old_acl_node_id,
       n.acl_node_id, n.kind = 'link'
FROM public.changes c
LEFT JOIN public.nodes n ON n.tenant_id = c.tenant_id AND n.id = c.node_id
WHERE c.xid >= pg_catalog.pg_snapshot_xmax($1)
  AND c.xid < pg_catalog.pg_snapshot_xmax(pg_catalog.pg_current_snapshot())
UNION ALL
SELECT c.tenant_id, c.op, c.path, c.old_path, c.node_id, c.acl_node_id, c.old_acl_node_id,
       n.acl_node_id, n.kind = 'link'
FROM public.changes c
LEFT JOIN public.nodes n ON n.tenant_id = c.tenant_id AND n.id = c.node_id
WHERE c.xid = ANY(ARRAY(SELECT pg_catalog.pg_snapshot_xip($1)));
END
$$;
REVOKE ALL ON FUNCTION mindmount_feed_rows(pg_snapshot) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION mindmount_feed_rows(pg_snapshot) TO mindmount_app;
