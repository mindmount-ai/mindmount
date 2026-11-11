-- Versions own content (issue #28, "O1"): each kept file version is one `versions` row that
-- owns its S3 object or, once it is no longer current, its inline text. `object_uploads`
-- holds the keys of uploads in flight and `object_deletes` the keys released for deletion,
-- so every object key is in exactly one of the three tables. `blobs`, `snapshots` and
-- `nodes.blob_sha256` go.
--
-- Pre-release: this migration carries no data. A development database that holds files is
-- recreated, not migrated (the new file check needs `current_version_id`).

-- Dropping the column also drops its foreign key, `nodes_blob` and the three kind checks,
-- which all name it.
ALTER TABLE nodes DROP COLUMN blob_sha256;
ALTER TABLE nodes ADD COLUMN current_version_id UUID;
ALTER TABLE nodes ADD CONSTRAINT nodes_file_shape CHECK (kind <> 'file' OR (
    target_id IS NULL AND traverse IS NULL AND snapshots IS NULL
    AND content_sha256 IS NOT NULL AND size_bytes IS NOT NULL
    AND current_version_id IS NOT NULL));
ALTER TABLE nodes ADD CONSTRAINT nodes_link_shape CHECK (kind <> 'link' OR (
    target_id IS NOT NULL AND traverse IS NOT NULL AND snapshots IS NULL
    AND content IS NULL AND current_version_id IS NULL));
ALTER TABLE nodes ADD CONSTRAINT nodes_dir_shape CHECK (kind <> 'dir' OR (
    target_id IS NULL AND traverse IS NULL
    AND content IS NULL AND current_version_id IS NULL));

-- `snapshots_blob` and `blobs_object_key` go with their tables.
DROP TABLE snapshots, blobs;

-- One row per kept file version. `object_key` is a blob version's object; `content` is the
-- inline text of a non-current version (the current version's text stays on its node, so the
-- read path needs no join). `superseded_at` is NULL while the row is its file's current
-- version and set when an overwrite keeps it: every file has a current row, so retention
-- reads only the superseded ones (`versions_kept`) instead of one row per file.
CREATE TABLE versions (
    tenant_id       UUID NOT NULL,
    id              UUID NOT NULL DEFAULT gen_random_uuid(),
    node_id         UUID NOT NULL,
    change_id       BIGINT NOT NULL,
    acl_node_id     UUID NOT NULL,
    object_key      TEXT,
    content         TEXT,
    content_sha256  BYTEA NOT NULL,
    size_bytes      BIGINT NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    superseded_at   TIMESTAMPTZ,
    PRIMARY KEY (tenant_id, id),
    CHECK (object_key IS NULL OR content IS NULL)
) PARTITION BY HASH (tenant_id);

CREATE UNIQUE INDEX versions_object_key ON versions (tenant_id, object_key)
    WHERE object_key IS NOT NULL;
CREATE INDEX versions_node ON versions (tenant_id, node_id, change_id DESC);
CREATE UNIQUE INDEX versions_change ON versions (tenant_id, change_id);
CREATE INDEX versions_kept ON versions (tenant_id, node_id, change_id DESC)
    WHERE superseded_at IS NOT NULL;

-- The key of an upload in flight, inserted before its first byte and refreshed by a
-- heartbeat while it runs.
CREATE TABLE object_uploads (
    tenant_id     UUID NOT NULL,
    object_key    TEXT NOT NULL,
    started_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    heartbeat_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, object_key)
) PARTITION BY HASH (tenant_id);

CREATE INDEX object_uploads_stale ON object_uploads (tenant_id, heartbeat_at);

-- Released keys, deleted from object storage once `next_attempt_at` (at first
-- `delete_after`, one grace after the release) has passed.
CREATE TABLE object_deletes (
    tenant_id        UUID NOT NULL,
    object_key       TEXT NOT NULL,
    enqueued_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- When the release's grace ends: the first due time, kept for operators reading the
    -- queue. `next_attempt_at` drives the worker and moves with backoff.
    delete_after     TIMESTAMPTZ NOT NULL,
    attempts         INTEGER NOT NULL DEFAULT 0,
    next_attempt_at  TIMESTAMPTZ NOT NULL,
    last_error       TEXT,
    PRIMARY KEY (tenant_id, object_key)
) PARTITION BY HASH (tenant_id);

CREATE INDEX object_deletes_due ON object_deletes (tenant_id, next_attempt_at);

DO $$
DECLARE
    tenant_table TEXT;
    remainder INT;
BEGIN
    FOREACH tenant_table IN ARRAY ARRAY['versions', 'object_uploads', 'object_deletes'] LOOP
        FOR remainder IN 0..31 LOOP
            EXECUTE format(
                'CREATE TABLE %I PARTITION OF %I FOR VALUES WITH (MODULUS 32, REMAINDER %s)',
                tenant_table || '_p' || remainder, tenant_table, remainder);
        END LOOP;
        EXECUTE format('ALTER TABLE %I ENABLE ROW LEVEL SECURITY', tenant_table);
        EXECUTE format(
            'CREATE POLICY tenant_isolation ON %I
                 USING (tenant_id = agent_fs_current_tenant())
                 WITH CHECK (tenant_id = agent_fs_current_tenant())',
            tenant_table);
        EXECUTE format('GRANT SELECT, INSERT, UPDATE, DELETE ON %I TO agent_fs_app', tenant_table);
    END LOOP;
END $$;
