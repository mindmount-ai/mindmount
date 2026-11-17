-- The change feed's cursor: the transaction that wrote each change, so a check reads the rows
-- that became visible between two snapshots (`pg_snapshot`), as PgQ reads. Every row of one
-- transaction has the same top-level id, savepoints included. No backfill: no live installs.

ALTER TABLE changes ADD COLUMN xid xid8 NOT NULL DEFAULT pg_current_xact_id();
-- The check, across tenants: one range probe per partition.
CREATE INDEX changes_xid ON changes (xid);
-- A catch-up, one tenant: through `changes_xid` it would count other tenants' rows against
-- its rows-read limit.
CREATE INDEX changes_tenant_xid ON changes (tenant_id, xid);

-- A definer function for the feed check; it reads `changes` only and returns routing columns
-- of the rows that became visible since `since`, for every tenant, and nothing of `nodes`. Called by name from the
-- check task only. It runs as its owner, the table owner, which row-level security does not
-- apply to; `search_path` is fixed with `pg_temp` last and every name is schema-qualified, so
-- a caller's objects cannot stand in for these. The parameter is a `pg_snapshot`, so a
-- malformed cursor fails at the cast, before the function runs. Every statement is static: no
-- SQL is built from text. What the check needs of the rows' nodes (the carrier now, whether it
-- is a link) it reads under row-level security, and only for tenants with subscriptions
-- (`mindmount_feed_nodes`).
--
-- A row is not visible in `since` when its transaction started at or after `since`'s xmax,
-- or was in progress then (PgQ's read). So the function reads the new range, and, only when
-- transactions were in progress at `since`, one lookup per such transaction; each probes
-- `changes_xid` in every partition. A row that is not committed yet is not visible to the
-- caller's snapshot, so a later call reads it, once. Each statement reads at most `max_rows`
-- (STRICT: a NULL limit reads nothing, never everything):
-- the check asks one row more than its limit, so it knows when it is over (and starts every
-- connection over) without reading a backlog whole.
--
-- Why two statements and not one: the function runs every check of every instance, and
-- nearly always finds nothing. A plan's cost then is its start-up, which grows with the
-- partitions each statement touches (32 per arm). Measured on Postgres 17 with nothing new:
-- both arms and a node join in one statement 2.7 ms a call; the new range alone 0.75 ms.
--
-- How it is planned, which `query_plans` checks:
-- - Each statement is prepared once per connection and runs as a generic plan
--   (`plan_cache_mode`): a custom plan per call cost more to plan than to run (about 13 ms
--   against 3 ms with 32 partitions).
-- - No parallel workers: starting them cost about 30 ms a call, for a read that usually
--   finds nothing.
-- - No JIT: a generic plan's estimates can pass `jit_above_cost`, and compiling then costs
--   tens of milliseconds a call for a read of a few rows.
-- - No sequential scans: a generic plan sized for a small partition would pick one there;
--   each partition must be probed by `changes_xid` however large it grows.
-- - Not knowing `since`, the planner estimates an open range at a third of each partition.
--   `xid < pg_snapshot_xmax(pg_current_snapshot())` closes it and changes no answer (a later
--   transaction is not visible to the caller anyway), so each partition is read by index.
CREATE FUNCTION mindmount_feed_rows(since pg_snapshot, max_rows bigint)
RETURNS TABLE (tenant_id uuid, op text, path text, old_path text, node_id uuid,
               acl_node_id uuid, old_acl_node_id uuid)
LANGUAGE plpgsql STABLE STRICT SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
SET max_parallel_workers_per_gather = 0
SET plan_cache_mode = force_generic_plan
SET jit = off
SET enable_seqscan = off
AS $$
BEGIN
RETURN QUERY
SELECT c.tenant_id, c.op, c.path, c.old_path, c.node_id, c.acl_node_id, c.old_acl_node_id
FROM public.changes c
WHERE c.xid >= pg_catalog.pg_snapshot_xmax($1)
  AND c.xid < pg_catalog.pg_snapshot_xmax(pg_catalog.pg_current_snapshot())
LIMIT $2;
IF EXISTS (SELECT FROM pg_catalog.pg_snapshot_xip($1)) THEN
    RETURN QUERY
SELECT c.tenant_id, c.op, c.path, c.old_path, c.node_id, c.acl_node_id, c.old_acl_node_id
FROM public.changes c
WHERE c.xid = ANY(ARRAY(SELECT pg_catalog.pg_snapshot_xip($1)))
LIMIT $2;
END IF;
END
$$;
REVOKE ALL ON FUNCTION mindmount_feed_rows(pg_snapshot, bigint) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION mindmount_feed_rows(pg_snapshot, bigint) TO mindmount_app;

-- What the check needs of the rows' nodes, per tenant with subscriptions on the instance and
-- rows in the check: each node's carrier now, and whether it is a link. A node that is gone
-- answers nothing (a deleted node has no carrier and is no link; an `unlink` row is known by
-- its op). Invoker's rights: for each tenant it sets the tenant transaction-locally and reads
-- `nodes` under row-level security, then puts back the tenant setting it found. Each tenant is
-- one JSON document (`feed::rows::with_node_facts`). Its `search_path` is fixed, `pg_temp` last,
-- so the statement's unqualified names are always the app's tables.
CREATE FUNCTION mindmount_feed_nodes(tenants text[])
RETURNS TABLE (grp integer, id uuid, acl_node_id uuid, is_link boolean)
LANGUAGE plpgsql
SET search_path = public, pg_catalog, pg_temp
SET max_parallel_workers_per_gather = 0
SET plan_cache_mode = force_generic_plan
SET jit = off
SET enable_seqscan = off
AS $$
#variable_conflict use_column
DECLARE
    tenant_before text := pg_catalog.current_setting('mindmount.tenant', true);
    g jsonb;
    g_tenant uuid;
    g_nodes uuid[];
BEGIN
    FOR i IN 1 .. coalesce(pg_catalog.array_length(tenants, 1), 0) LOOP
        g := tenants[i]::jsonb;
        g_tenant := (g ->> 'tenant')::uuid;
        g_nodes := ARRAY(SELECT pg_catalog.jsonb_array_elements_text(g -> 'nodes'))::uuid[];
        PERFORM pg_catalog.set_config('mindmount.tenant', g_tenant::text, true);
        IF coalesce(pg_catalog.array_length(g_nodes, 1), 0) > 100 THEN
            RETURN QUERY EXECUTE $custom$SELECT $3, f.* FROM (
SELECT n.id, n.acl_node_id, n.kind = 'link' FROM nodes n WHERE n.tenant_id = $1 AND n.id = ANY($2)) f$custom$
                USING g_tenant, g_nodes, i;
        ELSE
            RETURN QUERY SELECT i, f.* FROM (
SELECT n.id, n.acl_node_id, n.kind = 'link' FROM nodes n WHERE n.tenant_id = g_tenant AND n.id = ANY(g_nodes)) f;
        END IF;
    END LOOP;
    PERFORM pg_catalog.set_config('mindmount.tenant', coalesce(tenant_before, ''), true);
END
$$;
REVOKE ALL ON FUNCTION mindmount_feed_nodes(text[]) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION mindmount_feed_nodes(text[]) TO mindmount_app;

-- The reads of a check's (tenant, caller) groups, in one call: for each group, its readable
-- carriers and the stat of its paths, the statements `readable_carrier_ids` and `stat_many`
-- run (`feed::groups` holds their texts, which a test finds here). One round trip per check,
-- where one call per statement per group cost about 3 round trips and a plan each.
--
-- Security: invoker's rights (not SECURITY DEFINER). For each group it sets the tenant
-- transaction-locally, as `scope_to_tenant` does before the per-tenant calls, and runs the
-- same statements under row-level security: the same rights as those calls, and no new way
-- past row-level security. It puts back the tenant setting it found, and the check's
-- transaction always ends with a rollback.
--
-- Its `search_path` is fixed, `pg_temp` last, so the statements' unqualified names are always
-- the app's tables. Each group is one JSON document (`feed::groups::GroupAsk`). A group whose statements fail
-- (a value Postgres cannot take, a lock timeout) answers one `failed` row with the error's
-- SQLSTATE, inside its own block, and the other groups are read as usual.
--
-- The statements run as generic plans (`plan_cache_mode`): one plan per connection for every
-- tenant, where custom planning cost more than the reads (about 1.7 ms against 0.4 ms a group).
-- A group of more than 100 chain paths (a burst of new entries) runs the same stat text as
-- dynamic SQL instead, which Postgres plans for its values: a generic plan estimates a tenant
-- at its partition's rows per tenant, and for a tenant that grew since the last ANALYZE among
-- thousands of tiny ones it read all of the tenant's rows and compared each with every path
-- (about 1 s for 2,700 paths, past the statement timeout). Planning costs about 10 ms there,
-- small against such a read. `mindmount_feed_nodes` does the same above 100 nodes.
-- No JIT: the generic stat plan's estimates pass `jit_above_cost`, and compiling it cost about
-- 60 ms a group.
-- No sequential scans: a generic plan estimates one tenant at a few rows of a partition, and
-- would then read a whole `acl_entries` partition, every tenant's entries, per group. Their joins by key are probes
-- (`FEED_STAT_SQL`), which `query_plans` checks for a large tenant among many small ones.
CREATE FUNCTION mindmount_feed_groups(groups text[])
RETURNS TABLE (grp integer, part text, carriers uuid[], failure text,
               id uuid, path text, kind text, target_id uuid, target_path text,
               target_carrier uuid, target_kind text, traverse boolean, acl_node_id uuid,
               external_key text, object_key text, content_hash bytea, size_bytes bigint,
               media_type text, version bigint, metadata jsonb, created_by text,
               modified_by text, created_at timestamptz, modified_at timestamptz,
               history boolean, history_window_days integer, history_since timestamptz,
               history_until timestamptz, can_read boolean, can_write boolean,
               readable_below boolean[])
LANGUAGE plpgsql
SET search_path = public, pg_catalog, pg_temp
SET max_parallel_workers_per_gather = 0
SET plan_cache_mode = force_generic_plan
SET jit = off
SET enable_seqscan = off
AS $$
#variable_conflict use_column
DECLARE
    tenant_before text := pg_catalog.current_setting('mindmount.tenant', true);
    g jsonb;
    g_tenant uuid;
    g_principal text;
    g_groups text[];
    g_bypass boolean;
    g_chain text[];
    g_targets text[];
    g_lo text[];
    g_hi text[];
BEGIN
    FOR i IN 1 .. coalesce(pg_catalog.array_length(groups, 1), 0) LOOP
        BEGIN
            g := groups[i]::jsonb;
            g_tenant := (g ->> 'tenant')::uuid;
            g_principal := g ->> 'principal';
            g_groups := ARRAY(SELECT pg_catalog.jsonb_array_elements_text(g -> 'groups'));
            g_bypass := (g ->> 'bypass')::boolean;
            g_chain := ARRAY(SELECT pg_catalog.jsonb_array_elements_text(g -> 'chain'));
            g_targets := ARRAY(SELECT pg_catalog.jsonb_array_elements_text(g -> 'targets'));
            g_lo := ARRAY(SELECT pg_catalog.jsonb_array_elements_text(g -> 'lo'));
            g_hi := ARRAY(SELECT pg_catalog.jsonb_array_elements_text(g -> 'hi'));
            PERFORM pg_catalog.set_config('mindmount.tenant', g_tenant::text, true);
            grp := i;
            part := 'carriers';
            failure := NULL;
            carriers := NULL;
            IF (g ->> 'carriers')::boolean THEN
                carriers := ARRAY(
SELECT DISTINCT acl_node_id FROM acl_entries WHERE tenant_id = g_tenant AND can_read AND ((principal_type = 'user' AND principal_id = g_principal) OR (principal_type = 'group' AND principal_id = ANY(g_groups)) OR (principal_type = 'tenant' AND principal_id = '*')));
            END IF;
            RETURN NEXT;
            IF coalesce(pg_catalog.array_length(g_chain, 1), 0) > 100 THEN
                RETURN QUERY EXECUTE $custom$SELECT $9, 'stat'::text, NULL::uuid[], NULL::text, s.* FROM (
WITH chain AS (SELECT n.id, n.path, n.kind, n.target_id, t.path AS target_path, t.acl_node_id AS target_carrier, t.kind AS target_kind, n.traverse, n.acl_node_id, n.external_key, n.object_key, n.content_hash, n.size_bytes, n.media_type, n.version, n.metadata, n.created_by, n.modified_by, n.created_at, n.modified_at, n.history, n.history_window_days, n.history_since, n.history_until FROM nodes n LEFT JOIN LATERAL (
         SELECT t.path, t.acl_node_id, t.kind FROM nodes t
         WHERE t.tenant_id = $1 AND t.id = n.target_id OFFSET 0) t ON true WHERE n.tenant_id = $1 AND n.path = ANY($2))
         SELECT chain.*,
                coalesce(perm.can_read, false) AS can_read,
                coalesce(perm.can_write, false) AS can_write,
                CASE WHEN row_number() OVER () = 1 THEN below.readable_below END
                    AS readable_below
         FROM chain
         LEFT JOIN LATERAL (
             SELECT bool_or(a.can_read) AS can_read, bool_or(a.can_write) AS can_write
             FROM acl_entries a
             WHERE a.tenant_id = $1 AND a.acl_node_id = chain.acl_node_id AND ((principal_type = 'user' AND principal_id = $3) OR (principal_type = 'group' AND principal_id = ANY($4)) OR (principal_type = 'tenant' AND principal_id = '*'))
         ) perm ON true
         CROSS JOIN (
             SELECT ARRAY(
                 SELECT CASE WHEN NOT coalesce((
                            SELECT jsonb_object_agg(c.path, true) FROM chain c
                            WHERE c.kind <> 'dir') ? t.target, false)
                        THEN EXISTS (
                            SELECT 1 FROM nodes d
                            WHERE d.tenant_id = $1 AND d.path > t.lo AND d.path < t.hi
                              AND ($8 OR d.acl_node_id IN (
                                  SELECT r.acl_node_id FROM acl_entries r
                                  WHERE r.tenant_id = $1 AND r.can_read AND ((principal_type = 'user' AND principal_id = $3) OR (principal_type = 'group' AND principal_id = ANY($4)) OR (principal_type = 'tenant' AND principal_id = '*')))))
                        END
                 FROM unnest($5::text[], $6::text[], $7::text[]) WITH ORDINALITY
                      AS t(target, lo, hi, at)
                 ORDER BY t.at
             ) AS readable_below
         ) below) s$custom$
                    USING g_tenant, g_chain, g_principal, g_groups, g_targets, g_lo, g_hi, g_bypass, i;
            ELSE
            RETURN QUERY SELECT i, 'stat'::text, NULL::uuid[], NULL::text, s.* FROM (
WITH chain AS (SELECT n.id, n.path, n.kind, n.target_id, t.path AS target_path, t.acl_node_id AS target_carrier, t.kind AS target_kind, n.traverse, n.acl_node_id, n.external_key, n.object_key, n.content_hash, n.size_bytes, n.media_type, n.version, n.metadata, n.created_by, n.modified_by, n.created_at, n.modified_at, n.history, n.history_window_days, n.history_since, n.history_until FROM nodes n LEFT JOIN LATERAL (
         SELECT t.path, t.acl_node_id, t.kind FROM nodes t
         WHERE t.tenant_id = g_tenant AND t.id = n.target_id OFFSET 0) t ON true WHERE n.tenant_id = g_tenant AND n.path = ANY(g_chain))
         SELECT chain.*,
                coalesce(perm.can_read, false) AS can_read,
                coalesce(perm.can_write, false) AS can_write,
                CASE WHEN row_number() OVER () = 1 THEN below.readable_below END
                    AS readable_below
         FROM chain
         LEFT JOIN LATERAL (
             SELECT bool_or(a.can_read) AS can_read, bool_or(a.can_write) AS can_write
             FROM acl_entries a
             WHERE a.tenant_id = g_tenant AND a.acl_node_id = chain.acl_node_id AND ((principal_type = 'user' AND principal_id = g_principal) OR (principal_type = 'group' AND principal_id = ANY(g_groups)) OR (principal_type = 'tenant' AND principal_id = '*'))
         ) perm ON true
         CROSS JOIN (
             SELECT ARRAY(
                 SELECT CASE WHEN NOT coalesce((
                            SELECT jsonb_object_agg(c.path, true) FROM chain c
                            WHERE c.kind <> 'dir') ? t.target, false)
                        THEN EXISTS (
                            SELECT 1 FROM nodes d
                            WHERE d.tenant_id = g_tenant AND d.path > t.lo AND d.path < t.hi
                              AND (g_bypass OR d.acl_node_id IN (
                                  SELECT r.acl_node_id FROM acl_entries r
                                  WHERE r.tenant_id = g_tenant AND r.can_read AND ((principal_type = 'user' AND principal_id = g_principal) OR (principal_type = 'group' AND principal_id = ANY(g_groups)) OR (principal_type = 'tenant' AND principal_id = '*')))))
                        END
                 FROM unnest(g_targets::text[], g_lo::text[], g_hi::text[]) WITH ORDINALITY
                      AS t(target, lo, hi, at)
                 ORDER BY t.at
             ) AS readable_below
         ) below) s;
            END IF;
        EXCEPTION WHEN OTHERS THEN
            grp := i;
            part := 'failed';
            carriers := NULL;
            failure := SQLSTATE;
            RETURN NEXT;
        END;
    END LOOP;
    PERFORM pg_catalog.set_config('mindmount.tenant', coalesce(tenant_before, ''), true);
END
$$;
REVOKE ALL ON FUNCTION mindmount_feed_groups(text[]) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION mindmount_feed_groups(text[]) TO mindmount_app;
