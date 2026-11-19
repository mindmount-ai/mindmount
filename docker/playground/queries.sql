-- Load in psql with \i /playground/queries.sql, then \watch 1 re-runs the last query.
-- Each query is also a named variable: :tenants, :nodes, :changes, :deletes, :acl.

\set tenants 'SELECT external_id, id, created_at::time(0) FROM tenants ORDER BY created_at;'

\set nodes 'SELECT t.external_id AS tenant, n.path, n.kind, n.size_bytes, n.version, n.kind = ''file'' AND n.chunk_ids IS NULL AS inline, cardinality(n.chunk_ids) AS chunks, n.modified_by FROM nodes n JOIN tenants t ON t.id = n.tenant_id ORDER BY tenant, n.path;'

\set changes 'SELECT c.id, t.external_id AS tenant, c.op, c.path, c.old_path, c.size_bytes, c.principal, c.actor, c.created_at::time(0) FROM changes c JOIN tenants t ON t.id = c.tenant_id ORDER BY c.id DESC LIMIT 20;'

\set deletes 'SELECT t.external_id AS tenant, d.chunk_id, d.queued_at::time(0), d.next_attempt_at::time(0), d.attempts FROM object_deletes d JOIN tenants t ON t.id = d.tenant_id ORDER BY d.queued_at;'

\set acl 'SELECT t.external_id AS tenant, n.path, a.principal_type, a.principal_id, a.can_read, a.can_write, a.granted_by FROM acl_entries a JOIN nodes n ON n.tenant_id = a.tenant_id AND n.id = a.acl_node_id JOIN tenants t ON t.id = a.tenant_id ORDER BY tenant, n.path;'

\echo 'queries: :tenants :nodes :changes :deletes :acl   (then \\watch 1 to refresh)'
