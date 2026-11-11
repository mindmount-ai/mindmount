-- mindmount schema. The server connects as a login role that is a member of mindmount_app
-- and does not own these tables, so row-level security applies to it.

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

CREATE TABLE blobs (
    tenant_id     UUID NOT NULL,
    sha256        BYTEA NOT NULL,
    object_key    TEXT NOT NULL,
    size_bytes    BIGINT NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, sha256)
) PARTITION BY HASH (tenant_id);

CREATE TABLE nodes (
    tenant_id      UUID NOT NULL,
    id             UUID NOT NULL DEFAULT gen_random_uuid(),
    path           TEXT COLLATE "C" NOT NULL,
    name           TEXT COLLATE "C" GENERATED ALWAYS AS (substring(path FROM '[^/]*$')) STORED,
    kind           TEXT NOT NULL CHECK (kind IN ('file', 'link', 'dir')),
    target_id      UUID,
    traverse       BOOLEAN,
    acl_node_id    UUID NOT NULL,
    external_key   TEXT,
    content        TEXT,
    blob_sha256    BYTEA,
    content_sha256 BYTEA,
    size_bytes     BIGINT,
    media_type     TEXT,
    version        BIGINT NOT NULL DEFAULT 1,
    snapshots      BOOLEAN,
    metadata       JSONB NOT NULL DEFAULT '{}',
    created_by     TEXT NOT NULL,
    modified_by    TEXT NOT NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    modified_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, id),
    FOREIGN KEY (tenant_id, target_id)   REFERENCES nodes (tenant_id, id) ON DELETE CASCADE,
    FOREIGN KEY (tenant_id, acl_node_id) REFERENCES nodes (tenant_id, id),
    FOREIGN KEY (tenant_id, blob_sha256) REFERENCES blobs (tenant_id, sha256),
    CHECK (kind <> 'file' OR (target_id IS NULL AND traverse IS NULL AND snapshots IS NULL
           AND content_sha256 IS NOT NULL AND size_bytes IS NOT NULL
           AND ((content IS NULL) <> (blob_sha256 IS NULL)))),
    CHECK (kind <> 'link' OR (target_id IS NOT NULL AND traverse IS NOT NULL AND snapshots IS NULL
           AND content IS NULL AND blob_sha256 IS NULL)),
    CHECK (kind <> 'dir' OR (target_id IS NULL AND traverse IS NULL
           AND content IS NULL AND blob_sha256 IS NULL))
) PARTITION BY HASH (tenant_id);

CREATE UNIQUE INDEX nodes_path ON nodes (tenant_id, path)
    INCLUDE (acl_node_id, kind, size_bytes, modified_at, version);
CREATE INDEX nodes_links ON nodes (tenant_id, path) WHERE kind = 'link';
CREATE INDEX nodes_name ON nodes (tenant_id, name, path);
CREATE INDEX nodes_target ON nodes (tenant_id, target_id) WHERE target_id IS NOT NULL;
CREATE UNIQUE INDEX nodes_external_key ON nodes (tenant_id, external_key) WHERE external_key IS NOT NULL;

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

-- A sequence instead of an identity column: identity columns on partitioned tables need Postgres 17.
CREATE SEQUENCE changes_id_seq AS BIGINT;

CREATE TABLE changes (
    tenant_id        UUID NOT NULL,
    id               BIGINT NOT NULL DEFAULT nextval('changes_id_seq'),
    operation_id     UUID NOT NULL,
    node_id          UUID NOT NULL,
    op               TEXT NOT NULL CHECK (op IN ('create','write','edit','move','delete',
                                                 'link','unlink','acl','policy','restore',
                                                 'metadata')),
    path             TEXT COLLATE "C" NOT NULL,
    old_path         TEXT COLLATE "C",
    acl_node_id      UUID NOT NULL,
    old_acl_node_id  UUID,
    content_sha256   BYTEA,
    size_bytes       BIGINT,
    actor            TEXT NOT NULL,
    context          JSONB,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, id)
) PARTITION BY HASH (tenant_id);

CREATE INDEX changes_path ON changes (tenant_id, path, id DESC);
CREATE INDEX changes_old_path ON changes (tenant_id, old_path, id DESC) WHERE old_path IS NOT NULL;
CREATE INDEX changes_node ON changes (tenant_id, node_id, id DESC);

CREATE TABLE snapshots (
    tenant_id      UUID NOT NULL,
    change_id      BIGINT NOT NULL,
    node_id        UUID NOT NULL,
    acl_node_id    UUID NOT NULL,
    content        TEXT,
    blob_sha256    BYTEA,
    content_sha256 BYTEA NOT NULL,
    size_bytes     BIGINT NOT NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, change_id),
    FOREIGN KEY (tenant_id, blob_sha256) REFERENCES blobs (tenant_id, sha256),
    CHECK ((content IS NULL) <> (blob_sha256 IS NULL))
) PARTITION BY HASH (tenant_id);

CREATE INDEX snapshots_node ON snapshots (tenant_id, node_id, change_id DESC);

DO $$
DECLARE
    tenant_table TEXT;
    remainder INT;
BEGIN
    FOREACH tenant_table IN ARRAY ARRAY['blobs', 'nodes', 'acl_entries', 'changes', 'snapshots'] LOOP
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
GRANT USAGE ON SEQUENCE changes_id_seq TO mindmount_app;
GRANT EXECUTE ON FUNCTION mindmount_current_tenant() TO mindmount_app;
