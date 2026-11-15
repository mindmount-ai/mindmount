-- File history and content storage by key. A clean break: snapshots, blobs and their rows are
-- dropped, and no data is kept or converted.
--
-- A file's content over the inline limit is its own S3 object, named by nodes.object_key. One
-- key can be referenced by a node and any number of versions, and by more than one node after
-- a restore to another path, so its index is not unique. An object is queued in
-- object_deletes only once no node and no version references its key; uploads that have not
-- committed yet are object_uploads rows. Read rule: a file's bytes are content_bytes if set,
-- else the object at object_key if set, else content_text.

DROP TABLE snapshots;

ALTER TABLE nodes
    DROP CONSTRAINT nodes_file_shape,
    DROP CONSTRAINT nodes_link_shape,
    DROP CONSTRAINT nodes_file_has_content,
    DROP CONSTRAINT nodes_file_text_is_alone,
    DROP CONSTRAINT nodes_text_content_matches_size,
    DROP CONSTRAINT nodes_link_has_no_content,
    DROP CONSTRAINT nodes_dir_has_no_content;

-- Takes its foreign key to blobs and the nodes_blob index with it.
ALTER TABLE nodes DROP COLUMN blob_sha256;

DROP TABLE blobs;

ALTER TABLE nodes
    DROP COLUMN snapshots,
    ADD COLUMN object_key TEXT,
    -- The file's newest version, or NULL. Not a foreign key: versions are pruned on their own.
    ADD COLUMN history_change_id BIGINT,
    -- An anchor's history policy: NULL inherit, true on, false off.
    ADD COLUMN history BOOLEAN,
    ADD COLUMN history_window_days INTEGER,
    ADD COLUMN history_since TIMESTAMPTZ,
    ADD COLUMN history_until TIMESTAMPTZ;

-- The checks of migration 0005, with object_key in place of blob_sha256 and history in place
-- of snapshots.
ALTER TABLE nodes
    ADD CONSTRAINT nodes_file_shape CHECK (kind <> 'file' OR (target_id IS NULL
        AND traverse IS NULL AND history IS NULL
        AND content_sha256 IS NOT NULL AND size_bytes IS NOT NULL)),
    ADD CONSTRAINT nodes_link_shape CHECK (kind <> 'link' OR (target_id IS NOT NULL
        AND traverse IS NOT NULL AND history IS NULL)),
    ADD CONSTRAINT nodes_file_has_content CHECK (kind <> 'file'
        OR (num_nonnulls(content_bytes, object_key) <= 1
            AND num_nonnulls(content_text, content_bytes, object_key) >= 1)),
    ADD CONSTRAINT nodes_file_text_is_alone CHECK (kind <> 'file' OR content_text IS NULL
        OR num_nonnulls(content_bytes, object_key) = 0),
    ADD CONSTRAINT nodes_text_content_matches_size CHECK (kind <> 'file'
        OR content_bytes IS NOT NULL OR object_key IS NOT NULL
        OR octet_length(content_text) = size_bytes),
    ADD CONSTRAINT nodes_link_has_no_content CHECK (kind <> 'link'
        OR num_nonnulls(content_text, content_bytes, object_key) = 0),
    ADD CONSTRAINT nodes_dir_has_no_content CHECK (kind <> 'dir'
        OR num_nonnulls(content_text, content_bytes, object_key) = 0),
    ADD CONSTRAINT nodes_history_policy CHECK (history IS NOT TRUE
        OR (history_window_days BETWEEN 1 AND 365 AND history_since IS NOT NULL));

-- Whether any node still references a key, when a reference goes.
CREATE INDEX nodes_object_key ON nodes (tenant_id, object_key) WHERE object_key IS NOT NULL;
-- The anchors whose history is on, for a point-in-time view's check of the history starts
-- below its folder.
CREATE INDEX nodes_history_on ON nodes (tenant_id, path) WHERE history IS TRUE;

-- A point-in-time read at a time: the last change made at or before it, one probe.
CREATE INDEX changes_created ON changes (tenant_id, created_at, id);

ALTER TABLE changes
    DROP CONSTRAINT changes_op_check,
    ADD CONSTRAINT changes_op_check CHECK (op IN ('create', 'write', 'edit', 'move', 'delete',
        'link', 'unlink', 'acl', 'policy', 'restore', 'metadata', 'purge'));

-- A stored state of a file in its history. Every version except a delete version holds its own
-- content: a copy of the inline bytes, or the S3 key the live file had.
CREATE TABLE versions (
    tenant_id       UUID NOT NULL,
    change_id       BIGINT NOT NULL,        -- the change that started it; stable
    node_id         UUID NOT NULL,          -- not a foreign key: versions outlive nodes
    path            TEXT COLLATE "C" NOT NULL,   -- the start change's path; never changes
    parent_path     TEXT COLLATE "C" NOT NULL,   -- the folder that path is in; copied like path
    kind            TEXT NOT NULL CHECK (kind IN ('save', 'create', 'restore', 'move',
                                                  'delete', 'baseline')),
    content         BYTEA COMPRESSION lz4,  -- its own copy of the inline bytes, text or binary
    object_key      TEXT,                   -- its S3 key, shared with the node and other versions
    content_sha256  BYTEA,                  -- after merges; NULL on a delete version
    size_bytes      BIGINT,                 -- after merges; NULL on a delete version
    window_days     INTEGER NOT NULL CHECK (window_days BETWEEN 1 AND 365),
    policy_node_id  UUID NOT NULL,          -- the anchor whose policy made it
    updated_at      TIMESTAMPTZ NOT NULL,   -- its last merged save (a baseline: its start)
    superseded_by   BIGINT,                 -- the change that ended its state (its time: a join)
    expires_at      TIMESTAMPTZ,            -- that change's time + window_days
    PRIMARY KEY (tenant_id, change_id),
    CHECK (content IS NULL OR object_key IS NULL),
    CHECK (kind <> 'delete' OR (content IS NULL AND object_key IS NULL AND content_sha256 IS NULL)),
    CHECK (kind = 'delete' OR content IS NOT NULL OR object_key IS NOT NULL),
    CHECK ((superseded_by IS NULL) = (expires_at IS NULL))
) PARTITION BY HASH (tenant_id);
CREATE INDEX versions_node ON versions (tenant_id, node_id, change_id DESC);
CREATE INDEX versions_path ON versions (tenant_id, path, change_id DESC);
CREATE INDEX versions_parent ON versions (tenant_id, parent_path, path, change_id DESC);
CREATE INDEX versions_policy ON versions (tenant_id, policy_node_id);
CREATE INDEX versions_expiry ON versions (tenant_id, expires_at) WHERE expires_at IS NOT NULL;
CREATE INDEX versions_object_key ON versions (tenant_id, object_key)
    WHERE object_key IS NOT NULL;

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

-- Uploads whose write has not committed yet.
CREATE TABLE object_uploads (
    tenant_id     UUID NOT NULL,
    object_key    TEXT NOT NULL,
    started_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    heartbeat_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, object_key)
) PARTITION BY HASH (tenant_id);
CREATE INDEX object_uploads_stale ON object_uploads (tenant_id, heartbeat_at);

-- Objects to delete from S3: nothing references their keys any more.
CREATE TABLE object_deletes (
    tenant_id        UUID NOT NULL,
    object_key       TEXT NOT NULL,
    queued_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    attempts         INTEGER NOT NULL DEFAULT 0,
    next_attempt_at  TIMESTAMPTZ NOT NULL,   -- queued_at + grace, then moved by backoff
    PRIMARY KEY (tenant_id, object_key)
) PARTITION BY HASH (tenant_id);
CREATE INDEX object_deletes_due ON object_deletes (tenant_id, next_attempt_at);

DO $$
DECLARE
    tenant_table TEXT;
    remainder INT;
BEGIN
    FOREACH tenant_table IN ARRAY ARRAY['versions', 'folder_versions', 'object_uploads',
                                        'object_deletes'] LOOP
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
