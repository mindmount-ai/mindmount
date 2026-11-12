-- Small files are stored in Postgres whatever their content, so `content` becomes bytes and
-- `content_is_text` records whether the upload rule found them to be text (UTF-8 without NUL):
-- grep, edit and read-batch read only text rows. Content is compressed with lz4, which needs a
-- Postgres built with lz4 (the official images, RDS and Cloud SQL are).

ALTER TABLE nodes
    ALTER COLUMN content TYPE BYTEA USING convert_to(content, 'UTF8'),
    ALTER COLUMN content SET COMPRESSION lz4,
    ADD COLUMN content_is_text BOOLEAN;
UPDATE nodes SET content_is_text = true WHERE content IS NOT NULL;
ALTER TABLE nodes ADD CONSTRAINT nodes_content_has_text_flag
    CHECK ((content IS NULL) = (content_is_text IS NULL));

ALTER TABLE snapshots
    ALTER COLUMN content TYPE BYTEA USING convert_to(content, 'UTF8'),
    ALTER COLUMN content SET COMPRESSION lz4,
    ADD COLUMN content_is_text BOOLEAN;
UPDATE snapshots SET content_is_text = true WHERE content IS NOT NULL;
ALTER TABLE snapshots ADD CONSTRAINT snapshots_content_has_text_flag
    CHECK ((content IS NULL) = (content_is_text IS NULL));

-- SET COMPRESSION on a partitioned table is not relied on to reach its existing partitions:
-- set it on each one.
DO $$
DECLARE
    partition REGCLASS;
BEGIN
    FOR partition IN
        SELECT i.inhrelid::regclass FROM pg_inherits i
        WHERE i.inhparent IN ('nodes'::regclass, 'snapshots'::regclass)
    LOOP
        EXECUTE format('ALTER TABLE %s ALTER COLUMN content SET COMPRESSION lz4', partition);
    END LOOP;
END
$$;
