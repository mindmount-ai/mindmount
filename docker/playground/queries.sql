-- Load in psql with \i /playground/queries.sql, then \watch 1 re-runs the last query.
-- Each query is also a named variable: :tenants, :nodes, :changes, :versions, :deletes, :acl.

\set tenants 'SELECT external_id, id, created_at::time(0) FROM tenants ORDER BY created_at;'

\set nodes 'SELECT t.external_id AS tenant, n.path, n.kind, n.size_bytes, n.version, n.content IS NOT NULL AS inline, v.object_key IS NOT NULL AS in_s3, n.modified_by FROM nodes n JOIN tenants t ON t.id = n.tenant_id LEFT JOIN versions v ON v.tenant_id = n.tenant_id AND v.id = n.current_version_id ORDER BY tenant, n.path;'

\set changes 'SELECT c.id, t.external_id AS tenant, c.op, c.path, c.old_path, c.size_bytes, c.actor, c.created_at::time(0) FROM changes c JOIN tenants t ON t.id = c.tenant_id ORDER BY c.id DESC LIMIT 20;'

\set versions 'SELECT t.external_id AS tenant, n.path, v.change_id, v.superseded_at IS NULL AS current, v.size_bytes, v.object_key FROM versions v JOIN nodes n ON n.tenant_id = v.tenant_id AND n.id = v.node_id JOIN tenants t ON t.id = v.tenant_id ORDER BY tenant, n.path, v.change_id DESC;'

\set deletes 'SELECT t.external_id AS tenant, d.object_key, d.delete_after::time(0), d.attempts, d.last_error FROM object_deletes d JOIN tenants t ON t.id = d.tenant_id ORDER BY d.next_attempt_at;'

\set acl 'SELECT t.external_id AS tenant, n.path, a.principal_type, a.principal_id, a.can_read, a.can_write, a.granted_by FROM acl_entries a JOIN nodes n ON n.tenant_id = a.tenant_id AND n.id = a.acl_node_id JOIN tenants t ON t.id = a.tenant_id ORDER BY tenant, n.path;'

\echo 'queries: :tenants :nodes :changes :versions :deletes :acl   (then \\watch 1 to refresh)'
