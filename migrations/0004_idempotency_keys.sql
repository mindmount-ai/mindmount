-- Results of writes sent with an Idempotency-Key. A retry whose first attempt succeeded but
-- whose response was lost gets this result instead of a precondition failure.
CREATE TABLE idempotency_keys (
    tenant_id   UUID NOT NULL,
    key         UUID NOT NULL,
    -- Keys belong to the principal: a retry by another agent of the same principal replays.
    principal   TEXT NOT NULL,
    -- The operation and the paths it named: a result answers only a retry of the same
    -- operation on the same paths.
    operation   TEXT NOT NULL,
    paths       TEXT[] NOT NULL,
    status      SMALLINT NOT NULL,
    body        JSONB,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, key)
) PARTITION BY HASH (tenant_id);

-- The retention job deletes by age.
CREATE INDEX idempotency_keys_created ON idempotency_keys (tenant_id, created_at);

DO $$
DECLARE
    remainder INT;
BEGIN
    FOR remainder IN 0..31 LOOP
        EXECUTE format(
            'CREATE TABLE %I PARTITION OF idempotency_keys FOR VALUES WITH (MODULUS 32, REMAINDER %s)',
            'idempotency_keys_p' || remainder, remainder);
    END LOOP;
END $$;

ALTER TABLE idempotency_keys ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON idempotency_keys
    USING (tenant_id = mindmount_current_tenant())
    WITH CHECK (tenant_id = mindmount_current_tenant());
GRANT SELECT, INSERT, UPDATE, DELETE ON idempotency_keys TO mindmount_app;
