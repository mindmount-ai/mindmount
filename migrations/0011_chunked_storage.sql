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
