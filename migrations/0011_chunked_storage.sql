-- Chunked storage (spec `docs/specs/2026-11-17-chunked-storage.md`, Design §1): a file over
-- the inline limit is a list of 4 MiB chunks, each its own object under a key derived from its
-- id. `chunk_ids` holds the ids in order, beside `content_blocks`, which holds their block
-- hashes; a chunk is shared by every node and version that holds its id.
--
-- Invariant: a chunk id enters a manifest only (a) by copying it from a row the transaction
-- holds locked (`FOR SHARE` or `FOR UPDATE`), or (b) by adopting the transaction's own pending
-- upload (its `object_uploads` row, locked). Every manifest change bumps the file's version
-- number. So once no row holds an id, nothing can hold it again, and the release check below
-- needs no lock.
--
-- The schema has two definer functions, each a fixed read: `mindmount_feed_rows` (0010) and
-- `mindmount_unused_chunks` (below), whose statement is fixed but for the names of the
-- tenant's partitions it reads.

-- No NULL element, and at least one: a file over the inline limit has at least one chunk.
ALTER TABLE nodes
    ADD COLUMN chunk_ids UUID[],
    ADD CONSTRAINT nodes_chunk_ids_are_ids CHECK (chunk_ids IS NULL
        OR (cardinality(chunk_ids) > 0 AND array_position(chunk_ids, NULL) IS NULL));

ALTER TABLE versions
    ADD COLUMN chunk_ids UUID[],
    ADD CONSTRAINT versions_chunk_ids_are_ids CHECK (chunk_ids IS NULL
        OR (cardinality(chunk_ids) > 0 AND array_position(chunk_ids, NULL) IS NULL));

-- Whether any row still holds a chunk id, when the delete worker checks it. No pending list
-- (`fastupdate`): every probe scans a partition's whole pending list, up to
-- `gin_pending_list_limit` (4 MB), and a 1,000-id check of a large tenant took about 1.4 s with
-- a full one; without, about 6-8 ms in the database, under 100 ms a call. A write then adds its
-- entries to the index itself.
CREATE INDEX nodes_chunk_ids ON nodes USING gin (chunk_ids) WITH (fastupdate = off);
CREATE INDEX versions_chunk_ids ON versions USING gin (chunk_ids) WITH (fastupdate = off);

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


-- Part 2: `chunk_ids` replaces `object_key`. No conversion: no install holds data yet. A
-- database that still has a row in object storage fails the checks below (`content_blocks`
-- without `chunk_ids`), and a queued or pending key fails the new key column: recreate the
-- database.
--
-- Dropping the column drops its indexes (`nodes_object_key`, `versions_object_key`) and every
-- check that names it; each check comes back with `chunk_ids` in its place (0008, 0009).
ALTER TABLE nodes DROP COLUMN object_key;
ALTER TABLE versions DROP COLUMN object_key;

ALTER TABLE nodes
    ADD CONSTRAINT nodes_file_has_content CHECK (kind <> 'file'
        OR (num_nonnulls(content_bytes, chunk_ids) <= 1
            AND num_nonnulls(content_text, content_bytes, chunk_ids) >= 1)),
    ADD CONSTRAINT nodes_file_text_is_alone CHECK (kind <> 'file' OR content_text IS NULL
        OR num_nonnulls(content_bytes, chunk_ids) = 0),
    ADD CONSTRAINT nodes_text_content_matches_size CHECK (kind <> 'file'
        OR content_bytes IS NOT NULL OR chunk_ids IS NOT NULL
        OR octet_length(content_text) = size_bytes),
    ADD CONSTRAINT nodes_link_has_no_content CHECK (kind <> 'link'
        OR num_nonnulls(content_text, content_bytes, chunk_ids) = 0),
    ADD CONSTRAINT nodes_dir_has_no_content CHECK (kind <> 'dir'
        OR num_nonnulls(content_text, content_bytes, chunk_ids) = 0),
    ADD CONSTRAINT nodes_content_blocks_follow_chunk_ids
        CHECK ((chunk_ids IS NULL) = (content_blocks IS NULL)),
    ADD CONSTRAINT nodes_content_blocks_match_chunk_ids
        CHECK (content_blocks IS NULL
               OR octet_length(content_blocks) = 32 * cardinality(chunk_ids));

-- A version holds its inline bytes or its chunks, never both; a delete version holds
-- neither; any other version holds one.
ALTER TABLE versions
    ADD CONSTRAINT versions_inline_or_chunks CHECK (content IS NULL OR chunk_ids IS NULL),
    ADD CONSTRAINT versions_delete_has_no_content CHECK (kind <> 'delete'
        OR (content IS NULL AND chunk_ids IS NULL AND content_hash IS NULL)),
    ADD CONSTRAINT versions_has_content CHECK (kind = 'delete'
        OR content IS NOT NULL OR chunk_ids IS NOT NULL),
    ADD CONSTRAINT versions_content_blocks_follow_chunk_ids
        CHECK ((chunk_ids IS NULL) = (content_blocks IS NULL)),
    ADD CONSTRAINT versions_content_blocks_match_chunk_ids
        CHECK (content_blocks IS NULL
               OR octet_length(content_blocks) = 32 * cardinality(chunk_ids));

-- The pending uploads and the delete queue hold chunk ids; a chunk's key is derived from its
-- id (`ChunkKey`). A dropped id is queued by every remover, whether or not another row still
-- holds it: the delete worker checks it (`mindmount_unused_chunks`) before deleting.
ALTER TABLE object_uploads
    DROP COLUMN object_key,
    ADD COLUMN chunk_id UUID NOT NULL,
    ADD PRIMARY KEY (tenant_id, chunk_id);
ALTER TABLE object_deletes
    DROP COLUMN object_key,
    ADD COLUMN chunk_id UUID NOT NULL,
    ADD PRIMARY KEY (tenant_id, chunk_id);

-- `mindmount_feed_groups` (0010) returned `object_key`, which a stat no longer carries: its
-- return type changes, so it is dropped and created again, the same but for that column.
-- Its statement texts (`feed::groups`) are found here from now on.
DROP FUNCTION mindmount_feed_groups(text[]);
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
