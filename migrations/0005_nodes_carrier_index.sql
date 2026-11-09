-- The foreign-key check on (tenant_id, acl_node_id) when a node is deleted: without this
-- index every deleted node scanned its tenant's whole partition for nodes that name it as
-- their ACL carrier, so a folder delete grew with (deleted nodes x tenant nodes).
-- `acl_node_id` leads so that the planner never takes this index for a lookup by tenant
-- alone: with `tenant_id` first, a stale row estimate made the insert-side check (by
-- `(tenant_id, id)`) walk the whole tenant through it instead of the primary key.
CREATE INDEX nodes_carrier ON nodes (acl_node_id, tenant_id);
