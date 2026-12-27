-- Whether a file is executable: shared by every mount, and no part of the file's version.
ALTER TABLE nodes ADD COLUMN executable BOOLEAN NOT NULL DEFAULT false;

-- The function names a node's columns in its return type, which `CREATE OR REPLACE` cannot
-- change. The rest is as `0001_init.sql` has it.
DROP FUNCTION mindmount_feed_groups(text[]);
CREATE FUNCTION mindmount_feed_groups(groups text[])
RETURNS TABLE (grp integer, part text, carriers uuid[], failure text,
               id uuid, path text, kind text, target_id uuid, target_path text,
               target_carrier uuid, target_kind text, traverse boolean, acl_node_id uuid,
               external_key text, content_hash bytea, size_bytes bigint,
               media_type text, version bigint, metadata jsonb, created_by text,
               modified_by text, created_at timestamptz, modified_at timestamptz,
               history boolean, history_window_days integer, history_since timestamptz,
               history_until timestamptz, executable boolean, can_read boolean, can_write boolean,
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
WITH chain AS (SELECT n.id, n.path, n.kind, n.target_id, t.path AS target_path, t.acl_node_id AS target_carrier, t.kind AS target_kind, n.traverse, n.acl_node_id, n.external_key, n.content_hash, n.size_bytes, n.media_type, n.version, n.metadata, n.created_by, n.modified_by, n.created_at, n.modified_at, n.history, n.history_window_days, n.history_since, n.history_until, n.executable FROM nodes n LEFT JOIN LATERAL (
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
WITH chain AS (SELECT n.id, n.path, n.kind, n.target_id, t.path AS target_path, t.acl_node_id AS target_carrier, t.kind AS target_kind, n.traverse, n.acl_node_id, n.external_key, n.content_hash, n.size_bytes, n.media_type, n.version, n.metadata, n.created_by, n.modified_by, n.created_at, n.modified_at, n.history, n.history_window_days, n.history_since, n.history_until, n.executable FROM nodes n LEFT JOIN LATERAL (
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
