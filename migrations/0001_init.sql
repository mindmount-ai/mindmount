-- mindmount schema. The server connects as a login role that is a member of mindmount_app
-- and does not own these tables, so row-level security applies to it.
--
-- Pre-release: this file is edited in place, so a development database made from an earlier
-- version of it must be recreated.
--
-- Every tenant table is hash-partitioned by tenant_id into 32 partitions and has row-level
-- security on tenant_id.
--
-- A file's content is in one of three places, and its bytes are read from the first that is set:
--   content_bytes  the bytes of a small file, text or binary, kept in the row
--   chunk_ids      a file over the inline limit: a list of 4 MiB chunks, each its own object
--                  under a key derived from its id; content_blocks holds their block hashes
--   content_text   the text grep searches for the file (valid UTF-8 without NUL)
-- Content is compressed with lz4, which needs a Postgres built with lz4 (the official images,
-- RDS and Cloud SQL are).
--
-- Invariant for chunks: a chunk id enters a manifest only (a) by copying it from a row the
-- transaction holds locked (`FOR SHARE` or `FOR UPDATE`), or (b) by adopting the transaction's
-- own pending upload (its `object_uploads` row, locked). Every manifest change bumps the
-- file's version number. So once no row holds an id, nothing can hold it again, and the
-- release check (`mindmount_unused_chunks`) needs no lock.

DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'mindmount_app') THEN
        CREATE ROLE mindmount_app NOLOGIN;
    END IF;
END $$;

CREATE FUNCTION mindmount_current_tenant() RETURNS uuid
LANGUAGE sql STABLE
AS $$ SELECT nullif(current_setting('mindmount.tenant', true), '')::uuid $$;

CREATE TABLE tenants (
    id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    external_id  TEXT NOT NULL UNIQUE,
    settings     JSONB NOT NULL DEFAULT '{}',
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE nodes (
    tenant_id           UUID NOT NULL,
    id                  UUID NOT NULL DEFAULT gen_random_uuid(),
    path                TEXT COLLATE "C" NOT NULL,
    name                TEXT COLLATE "C" GENERATED ALWAYS AS (substring(path FROM '[^/]*$')) STORED,
    kind                TEXT NOT NULL CHECK (kind IN ('file', 'link', 'dir')),
    target_id           UUID,
    traverse            BOOLEAN,
    acl_node_id         UUID NOT NULL,
    external_key        TEXT,
    content_text        TEXT COMPRESSION lz4,
    -- The Dropbox content hash: SHA-256 of each 4 MiB block, then SHA-256 of the concatenated
    -- block digests.
    content_hash        BYTEA,
    size_bytes          BIGINT,
    media_type          TEXT,
    version             BIGINT NOT NULL DEFAULT 1,
    metadata            JSONB NOT NULL DEFAULT '{}',
    created_by          TEXT NOT NULL,
    modified_by         TEXT NOT NULL,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    modified_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    content_bytes       BYTEA COMPRESSION lz4,
    -- The file's newest version, or NULL. Not a foreign key: versions are pruned on their own.
    history_change_id   BIGINT,
    -- An anchor's history policy: NULL inherit, true on, false off.
    history             BOOLEAN,
    history_window_days INTEGER,
    history_since       TIMESTAMPTZ,
    history_until       TIMESTAMPTZ,
    -- The block hashes of the chunks (32 bytes per chunk, in order), so a delta write can
    -- rehash only the blocks it changes. Inline content keeps none: its hash is computed from
    -- its bytes.
    content_blocks      BYTEA,
    chunk_ids           UUID[],
    PRIMARY KEY (tenant_id, id),
    FOREIGN KEY (tenant_id, target_id)   REFERENCES nodes (tenant_id, id) ON DELETE CASCADE,
    FOREIGN KEY (tenant_id, acl_node_id) REFERENCES nodes (tenant_id, id),
    CONSTRAINT nodes_file_shape CHECK (kind <> 'file' OR (target_id IS NULL
        AND traverse IS NULL AND history IS NULL
        AND content_hash IS NOT NULL AND size_bytes IS NOT NULL)),
    CONSTRAINT nodes_link_shape CHECK (kind <> 'link' OR (target_id IS NOT NULL
        AND traverse IS NOT NULL AND history IS NULL)),
    CONSTRAINT nodes_dir_shape CHECK (kind <> 'dir' OR (target_id IS NULL
        AND traverse IS NULL)),
    CONSTRAINT nodes_file_has_content CHECK (kind <> 'file'
        OR (num_nonnulls(content_bytes, chunk_ids) <= 1
            AND num_nonnulls(content_text, content_bytes, chunk_ids) >= 1)),
    CONSTRAINT nodes_file_text_is_alone CHECK (kind <> 'file' OR content_text IS NULL
        OR num_nonnulls(content_bytes, chunk_ids) = 0),
    CONSTRAINT nodes_text_content_matches_size CHECK (kind <> 'file'
        OR content_bytes IS NOT NULL OR chunk_ids IS NOT NULL
        OR octet_length(content_text) = size_bytes),
    CONSTRAINT nodes_link_has_no_content CHECK (kind <> 'link'
        OR num_nonnulls(content_text, content_bytes, chunk_ids) = 0),
    CONSTRAINT nodes_dir_has_no_content CHECK (kind <> 'dir'
        OR num_nonnulls(content_text, content_bytes, chunk_ids) = 0),
    CONSTRAINT nodes_history_policy CHECK (history IS NOT TRUE
        OR (history_window_days BETWEEN 1 AND 365 AND history_since IS NOT NULL)),
    CONSTRAINT nodes_content_blocks_follow_chunk_ids
        CHECK ((chunk_ids IS NULL) = (content_blocks IS NULL)),
    CONSTRAINT nodes_content_blocks_match_chunk_ids
        CHECK (content_blocks IS NULL
               OR octet_length(content_blocks) = 32 * cardinality(chunk_ids)),
    CONSTRAINT nodes_content_blocks_match_size
        CHECK (content_blocks IS NULL
               OR octet_length(content_blocks) = 32 * ((size_bytes + 4194303) / 4194304)),
    -- No NULL element, and at least one: a file over the inline limit has at least one chunk.
    CONSTRAINT nodes_chunk_ids_are_ids CHECK (chunk_ids IS NULL
        OR (cardinality(chunk_ids) > 0 AND array_position(chunk_ids, NULL) IS NULL))
) PARTITION BY HASH (tenant_id);

CREATE UNIQUE INDEX nodes_path ON nodes (tenant_id, path)
    INCLUDE (acl_node_id, kind, size_bytes, modified_at, version);
CREATE INDEX nodes_links ON nodes (tenant_id, path) WHERE kind = 'link';
CREATE INDEX nodes_name ON nodes (tenant_id, name, path);
CREATE INDEX nodes_target ON nodes (tenant_id, target_id) WHERE target_id IS NOT NULL;
CREATE UNIQUE INDEX nodes_external_key ON nodes (tenant_id, external_key) WHERE external_key IS NOT NULL;
-- The foreign-key check on (tenant_id, acl_node_id) when a node is deleted: without this
-- index every deleted node scanned its tenant's whole partition for nodes that name it as
-- their ACL carrier, so a folder delete grew with (deleted nodes x tenant nodes).
-- `acl_node_id` leads so that the planner never takes this index for a lookup by tenant
-- alone: with `tenant_id` first, a stale row estimate made the insert-side check (by
-- `(tenant_id, id)`) walk the whole tenant through it instead of the primary key.
CREATE INDEX nodes_carrier ON nodes (acl_node_id, tenant_id);
-- The anchors whose history is on, for a point-in-time view's check of the history starts
-- below its folder.
CREATE INDEX nodes_history_on ON nodes (tenant_id, path) WHERE history IS TRUE;
-- Whether any row still holds a chunk id, when the delete worker checks it. No pending list
-- (`fastupdate`): every probe scans a partition's whole pending list, up to
-- `gin_pending_list_limit` (4 MB), and a 1,000-id check of a large tenant took about 1.4 s with
-- a full one; without, about 6-8 ms in the database, under 100 ms a call. A write then adds its
-- entries to the index itself.
CREATE INDEX nodes_chunk_ids ON nodes USING gin (chunk_ids) WITH (fastupdate = off);

CREATE TABLE acl_entries (
    tenant_id       UUID NOT NULL,
    acl_node_id     UUID NOT NULL,
    principal_type  TEXT NOT NULL CHECK (principal_type IN ('user', 'group', 'tenant')),
    principal_id    TEXT NOT NULL,
    can_read        BOOLEAN NOT NULL,
    can_write       BOOLEAN NOT NULL CHECK (can_read OR NOT can_write),
    granted_by      TEXT NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, acl_node_id, principal_type, principal_id),
    FOREIGN KEY (tenant_id, acl_node_id) REFERENCES nodes (tenant_id, id) ON DELETE CASCADE
) PARTITION BY HASH (tenant_id);

CREATE INDEX acl_entries_principal ON acl_entries (tenant_id, principal_type, principal_id, acl_node_id);

CREATE TABLE changes (
    tenant_id        UUID NOT NULL,
    id               BIGINT GENERATED ALWAYS AS IDENTITY,
    operation_id     UUID NOT NULL,
    node_id          UUID NOT NULL,
    op               TEXT NOT NULL CHECK (op IN ('create', 'write', 'edit', 'move', 'delete',
                                                 'link', 'unlink', 'acl', 'policy', 'restore',
                                                 'metadata', 'purge')),
    path             TEXT COLLATE "C" NOT NULL,
    old_path         TEXT COLLATE "C",
    acl_node_id      UUID NOT NULL,
    old_acl_node_id  UUID,
    content_hash     BYTEA,
    size_bytes       BIGINT,
    principal        TEXT NOT NULL,
    actor            TEXT NOT NULL,
    context          JSONB,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- The change feed's cursor: the transaction that wrote each change, so a check reads the
    -- rows that became visible between two snapshots (`pg_snapshot`), as PgQ reads. Every row
    -- of one transaction has the same top-level id, savepoints included.
    xid              xid8 NOT NULL DEFAULT pg_current_xact_id(),
    PRIMARY KEY (tenant_id, id)
) PARTITION BY HASH (tenant_id);

CREATE INDEX changes_path ON changes (tenant_id, path, id DESC);
CREATE INDEX changes_old_path ON changes (tenant_id, old_path, id DESC) WHERE old_path IS NOT NULL;
CREATE INDEX changes_node ON changes (tenant_id, node_id, id DESC);
-- A point-in-time read at a time: the last change made at or before it, one probe.
CREATE INDEX changes_created ON changes (tenant_id, created_at, id);
-- The feed check, across tenants: one range probe per partition.
CREATE INDEX changes_xid ON changes (xid);
-- A feed catch-up, one tenant: through `changes_xid` it would count other tenants' rows
-- against its rows-read limit.
CREATE INDEX changes_tenant_xid ON changes (tenant_id, xid);

-- A stored state of a file in its history. Every version except a delete version holds its own
-- content: a copy of the inline bytes, or the chunks the live file had.
CREATE TABLE versions (
    tenant_id       UUID NOT NULL,
    change_id       BIGINT NOT NULL,        -- the change that started it; stable
    node_id         UUID NOT NULL,          -- not a foreign key: versions outlive nodes
    path            TEXT COLLATE "C" NOT NULL,   -- the start change's path; never changes
    parent_path     TEXT COLLATE "C" NOT NULL,   -- the folder that path is in; copied like path
    kind            TEXT NOT NULL CHECK (kind IN ('save', 'create', 'restore', 'move',
                                                  'delete', 'baseline')),
    content         BYTEA COMPRESSION lz4,  -- its own copy of the inline bytes, text or binary
    content_hash    BYTEA,                  -- after merges; NULL on a delete version
    size_bytes      BIGINT,                 -- after merges; NULL on a delete version
    window_days     INTEGER NOT NULL CHECK (window_days BETWEEN 1 AND 365),
    policy_node_id  UUID NOT NULL,          -- the anchor whose policy made it
    updated_at      TIMESTAMPTZ NOT NULL,   -- its last merged save (a baseline: its start)
    superseded_by   BIGINT,                 -- the change that ended its state (its time: a join)
    expires_at      TIMESTAMPTZ,            -- that change's time + window_days
    content_blocks  BYTEA,
    chunk_ids       UUID[],                 -- chunks are shared with the node and other versions
    PRIMARY KEY (tenant_id, change_id),
    CONSTRAINT versions_superseded_has_expiry CHECK ((superseded_by IS NULL) = (expires_at IS NULL)),
    CONSTRAINT versions_chunk_ids_are_ids CHECK (chunk_ids IS NULL
        OR (cardinality(chunk_ids) > 0 AND array_position(chunk_ids, NULL) IS NULL)),
    -- A version holds its inline bytes or its chunks, never both; a delete version holds
    -- neither; any other version holds one.
    CONSTRAINT versions_inline_or_chunks CHECK (content IS NULL OR chunk_ids IS NULL),
    CONSTRAINT versions_delete_has_no_content CHECK (kind <> 'delete'
        OR (content IS NULL AND chunk_ids IS NULL AND content_hash IS NULL)),
    CONSTRAINT versions_has_content CHECK (kind = 'delete'
        OR content IS NOT NULL OR chunk_ids IS NOT NULL),
    CONSTRAINT versions_content_blocks_follow_chunk_ids
        CHECK ((chunk_ids IS NULL) = (content_blocks IS NULL)),
    CONSTRAINT versions_content_blocks_match_chunk_ids
        CHECK (content_blocks IS NULL
               OR octet_length(content_blocks) = 32 * cardinality(chunk_ids)),
    CONSTRAINT versions_content_blocks_match_size
        CHECK (content_blocks IS NULL
               OR octet_length(content_blocks) = 32 * ((size_bytes + 4194303) / 4194304))
) PARTITION BY HASH (tenant_id);
CREATE INDEX versions_node ON versions (tenant_id, node_id, change_id DESC);
CREATE INDEX versions_path ON versions (tenant_id, path, change_id DESC);
CREATE INDEX versions_parent ON versions (tenant_id, parent_path, path, change_id DESC);
CREATE INDEX versions_policy ON versions (tenant_id, policy_node_id);
CREATE INDEX versions_expiry ON versions (tenant_id, expires_at) WHERE expires_at IS NOT NULL;
CREATE INDEX versions_chunk_ids ON versions USING gin (chunk_ids) WITH (fastupdate = off);

-- When a folder existed, while its parent is versioned.
CREATE TABLE folder_versions (
    tenant_id       UUID NOT NULL,
    path            TEXT COLLATE "C" NOT NULL,
    parent_path     TEXT COLLATE "C" NOT NULL,
    change_id       BIGINT NOT NULL,        -- the change that started it (first file under it)
    superseded_by   BIGINT,                 -- the change that ended it (last file left)
    expires_at      TIMESTAMPTZ,            -- that change's time + window_days
    ended_carrier   UUID,                   -- the folder's own carrier when it ended
    window_days     INTEGER NOT NULL CHECK (window_days BETWEEN 1 AND 365),
    policy_node_id  UUID NOT NULL,
    PRIMARY KEY (tenant_id, change_id, path),
    CHECK ((superseded_by IS NULL) = (expires_at IS NULL)),
    CHECK ((superseded_by IS NULL) = (ended_carrier IS NULL))
) PARTITION BY HASH (tenant_id);
CREATE INDEX folder_versions_parent ON folder_versions (tenant_id, parent_path, path, change_id DESC);
CREATE INDEX folder_versions_open ON folder_versions (tenant_id, path) WHERE superseded_by IS NULL;
CREATE INDEX folder_versions_policy ON folder_versions (tenant_id, policy_node_id);
CREATE INDEX folder_versions_expiry ON folder_versions (tenant_id, expires_at)
    WHERE expires_at IS NOT NULL;

-- Chunks whose write has not committed yet.
CREATE TABLE object_uploads (
    tenant_id     UUID NOT NULL,
    started_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    heartbeat_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    chunk_id      UUID NOT NULL,
    PRIMARY KEY (tenant_id, chunk_id)
) PARTITION BY HASH (tenant_id);
CREATE INDEX object_uploads_stale ON object_uploads (tenant_id, heartbeat_at);

-- Chunk objects to delete from S3. A dropped id is queued by every remover, whether or not
-- another row still holds it: the delete worker checks it (`mindmount_unused_chunks`) before
-- deleting.
CREATE TABLE object_deletes (
    tenant_id        UUID NOT NULL,
    queued_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    attempts         INTEGER NOT NULL DEFAULT 0,
    next_attempt_at  TIMESTAMPTZ NOT NULL,   -- queued_at + grace, then moved by backoff
    chunk_id         UUID NOT NULL,
    PRIMARY KEY (tenant_id, chunk_id)
) PARTITION BY HASH (tenant_id);
CREATE INDEX object_deletes_due ON object_deletes (tenant_id, next_attempt_at);

-- Results of writes sent with an Idempotency-Key. A retry whose first attempt succeeded but
-- whose response was lost gets this result instead of a precondition failure.
CREATE TABLE idempotency_keys (
    tenant_id   UUID NOT NULL,
    key         UUID NOT NULL,
    -- Keys belong to the principal: a retry by another agent of the same principal replays.
    principal   TEXT NOT NULL,
    -- The operation and the paths it named: a result answers only a retry of the same
    -- operation on the same paths.
    operation   TEXT NOT NULL,
    paths       TEXT[] NOT NULL,
    status      SMALLINT NOT NULL,
    body        JSONB,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, key)
) PARTITION BY HASH (tenant_id);

-- The retention job deletes by age.
CREATE INDEX idempotency_keys_created ON idempotency_keys (tenant_id, created_at);

DO $$
DECLARE
    tenant_table TEXT;
    remainder INT;
BEGIN
    FOREACH tenant_table IN ARRAY ARRAY['nodes', 'acl_entries', 'changes', 'versions',
                                        'folder_versions', 'object_uploads', 'object_deletes',
                                        'idempotency_keys'] LOOP
        FOR remainder IN 0..31 LOOP
            EXECUTE format(
                'CREATE TABLE %I PARTITION OF %I FOR VALUES WITH (MODULUS 32, REMAINDER %s)',
                tenant_table || '_p' || remainder, tenant_table, remainder);
        END LOOP;
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tenant_table);
        EXECUTE format(
            'CREATE POLICY tenant_isolation ON %I
                 USING (tenant_id = mindmount_current_tenant())
                 WITH CHECK (tenant_id = mindmount_current_tenant())',
            tenant_table);
        EXECUTE format('GRANT SELECT, INSERT, UPDATE, DELETE ON %I TO mindmount_app', tenant_table);
    END LOOP;
END $$;

GRANT SELECT, INSERT ON tenants TO mindmount_app;
GRANT UPDATE (settings) ON tenants TO mindmount_app;
GRANT EXECUTE ON FUNCTION mindmount_current_tenant() TO mindmount_app;

-- When each background job last finished, shared by every server instance and kept across
-- restarts. Not tenant data, so no row-level security. A job with no row is due.
CREATE TABLE job_runs (
    job              TEXT PRIMARY KEY,
    last_finished_at TIMESTAMPTZ NOT NULL
);
GRANT SELECT, INSERT, UPDATE ON job_runs TO mindmount_app;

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

-- Of the ids given, the ones no node and no version of the current tenant holds, each once
-- (`chunks::release::UNUSED_CHUNKS_QUERY`, which a test finds here). The delete worker calls it
-- in a tenant transaction before it deletes a chunk's object.
--
-- Why a function: under row-level security Postgres uses an index only for leakproof
-- operators, and `@>` is not one, so the GIN indexes would never be read. It runs as its
-- owner, the table owner, which row-level security does not apply to.
--
-- Why it is safe: it reads only `nodes` and `versions`, of the tenant the caller's transaction
-- is scoped to (`mindmount.tenant`, never a parameter; unset or empty, it answers nothing), and
-- returns only ids the caller passed. An id of another tenant is answered "unused" from the
-- caller's rows: the answer that tells nothing of the other tenant, and its object key is
-- built under the caller's tenant prefix, so no other tenant's object can be deleted through
-- it. `search_path` is fixed with `pg_temp` last and every name is schema-qualified, so a
-- caller's objects cannot stand in for these.
--
-- How it reads, which `query_plans` checks: each id is one probe of the GIN index on
-- `chunk_ids` of the tenant's partition of each table, stopping at the first holder; the
-- tenant is a recheck (`IS NOT DISTINCT FROM`), which no index can use. Two choices, measured
-- with 1,000 ids on a large tenant:
-- - Not `tenant_id = t`: a generic plan estimates a tenant at its partition's rows per tenant,
--   a few rows among thousands of small tenants, and picked a tenant btree, then read all of
--   the tenant's rows once per id. The recheck has one plan whatever the statistics.
-- - The partition by name, not the parent table: without `tenant_id = t` nothing prunes, and
--   probing all 32 partitions of both tables took about 3.9 s a check. So the function finds
--   each table's partition of the tenant from one of its rows (a table with none holds
--   nothing: an empty relation stands in) and runs the statement as dynamic SQL on it. This
--   is the one statement here built from text: only the partitions' names, from `regclass`,
--   which quotes them; the ids and the tenant are passed with `USING`.
-- No parallel workers, no JIT, and no sequential scans, as `mindmount_feed_rows`; the partition
-- lookups are one generic plan per connection (`plan_cache_mode`).
CREATE FUNCTION mindmount_unused_chunks(ids uuid[])
RETURNS SETOF uuid
LANGUAGE plpgsql STABLE STRICT SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
SET max_parallel_workers_per_gather = 0
SET plan_cache_mode = force_generic_plan
SET jit = off
SET enable_seqscan = off
AS $$
DECLARE
    t uuid := nullif(pg_catalog.current_setting('mindmount.tenant', true), '')::uuid;
    no_rows constant text := '(SELECT NULL::uuid[] AS chunk_ids, NULL::uuid AS tenant_id WHERE false)';
    nodes_partition regclass;
    versions_partition regclass;
BEGIN
    IF t IS NULL THEN
        RETURN;
    END IF;
    nodes_partition := (SELECT n.tableoid::regclass FROM public.nodes n WHERE n.tenant_id = t LIMIT 1);
    versions_partition := (SELECT v.tableoid::regclass FROM public.versions v WHERE v.tenant_id = t LIMIT 1);
    RETURN QUERY EXECUTE pg_catalog.format($unused$SELECT c.id FROM (SELECT DISTINCT u.id FROM pg_catalog.unnest($1::uuid[]) AS u(id)) c
WHERE NOT EXISTS (SELECT 1 FROM %1$s n
                  WHERE n.chunk_ids @> ARRAY[c.id] AND n.tenant_id IS NOT DISTINCT FROM $2)
  AND NOT EXISTS (SELECT 1 FROM %2$s v
                  WHERE v.chunk_ids @> ARRAY[c.id] AND v.tenant_id IS NOT DISTINCT FROM $2)$unused$,
        coalesce(nodes_partition::text, no_rows), coalesce(versions_partition::text, no_rows))
        USING ids, t;
END
$$;
REVOKE ALL ON FUNCTION mindmount_unused_chunks(uuid[]) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION mindmount_unused_chunks(uuid[]) TO mindmount_app;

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
               external_key text, content_hash bytea, size_bytes bigint,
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
WITH chain AS (SELECT n.id, n.path, n.kind, n.target_id, t.path AS target_path, t.acl_node_id AS target_carrier, t.kind AS target_kind, n.traverse, n.acl_node_id, n.external_key, n.content_hash, n.size_bytes, n.media_type, n.version, n.metadata, n.created_by, n.modified_by, n.created_at, n.modified_at, n.history, n.history_window_days, n.history_since, n.history_until FROM nodes n LEFT JOIN LATERAL (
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
WITH chain AS (SELECT n.id, n.path, n.kind, n.target_id, t.path AS target_path, t.acl_node_id AS target_carrier, t.kind AS target_kind, n.traverse, n.acl_node_id, n.external_key, n.content_hash, n.size_bytes, n.media_type, n.version, n.metadata, n.created_by, n.modified_by, n.created_at, n.modified_at, n.history, n.history_window_days, n.history_since, n.history_until FROM nodes n LEFT JOIN LATERAL (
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
