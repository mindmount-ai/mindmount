-- The unreferenced-blob sweep's NOT EXISTS checks, the foreign-key checks when a blobs row is
-- deleted, and the orphan-object sweep's lookup by object_key.
CREATE INDEX nodes_blob ON nodes (tenant_id, blob_sha256) WHERE blob_sha256 IS NOT NULL;
CREATE INDEX snapshots_blob ON snapshots (tenant_id, blob_sha256) WHERE blob_sha256 IS NOT NULL;
CREATE INDEX blobs_object_key ON blobs (tenant_id, object_key);
