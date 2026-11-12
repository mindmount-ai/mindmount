-- Small files are stored in Postgres whatever their content. A file's row keeps it in one of
-- two columns:
--   content_text  the text grep searches for the file (its searchable text). Today it is the
--                 content of a small text file (valid UTF-8 without NUL); later it will also
--                 hold text extracted from a binary document, such as a docx turned into
--                 markdown.
--   content_bytes the original bytes of a small binary file.
-- Larger files stay in object storage (blob_sha256). Read rule: a file's bytes are
-- content_bytes if set, else the blob if blob_sha256 is set, else content_text.
--
-- The read rule serves content_text as the file's bytes only when content_bytes and
-- blob_sha256 are both NULL, so content_text must be the file's content exactly in that case.
-- For now the check below is strict: a file sets exactly one of the three. The extraction work
-- will relax it to allow content_text beside content_bytes or blob_sha256, and must keep
-- "content_text is the content only when content_bytes and blob_sha256 are both NULL" true,
-- or the read rule would serve extracted text as the file.
--
-- Snapshots keep a version's original bytes, text or binary, in content (BYTEA); restore
-- re-derives text or binary from the bytes with the upload rule.
--
-- Content is compressed with lz4, which needs a Postgres built with lz4 (the official images,
-- RDS and Cloud SQL are).

ALTER TABLE nodes RENAME COLUMN content TO content_text;
ALTER TABLE nodes
    ALTER COLUMN content_text SET COMPRESSION lz4,
    ADD COLUMN content_bytes BYTEA COMPRESSION lz4;

-- The checks from 0001 were unnamed and mixed the storage rule into each kind's shape: replace
-- them with named shape checks and named storage checks.
ALTER TABLE nodes
    DROP CONSTRAINT nodes_check,
    DROP CONSTRAINT nodes_check1,
    DROP CONSTRAINT nodes_check2,
    ADD CONSTRAINT nodes_file_shape CHECK (kind <> 'file' OR (target_id IS NULL
        AND traverse IS NULL AND snapshots IS NULL
        AND content_sha256 IS NOT NULL AND size_bytes IS NOT NULL)),
    ADD CONSTRAINT nodes_link_shape CHECK (kind <> 'link' OR (target_id IS NOT NULL
        AND traverse IS NOT NULL AND snapshots IS NULL)),
    ADD CONSTRAINT nodes_dir_shape CHECK (kind <> 'dir' OR (target_id IS NULL
        AND traverse IS NULL)),
    ADD CONSTRAINT nodes_file_content CHECK (kind <> 'file'
        OR num_nonnulls(content_text, content_bytes, blob_sha256) = 1),
    ADD CONSTRAINT nodes_link_has_no_content CHECK (kind <> 'link'
        OR num_nonnulls(content_text, content_bytes, blob_sha256) = 0),
    ADD CONSTRAINT nodes_dir_has_no_content CHECK (kind <> 'dir'
        OR num_nonnulls(content_text, content_bytes, blob_sha256) = 0);

ALTER TABLE snapshots
    ALTER COLUMN content TYPE BYTEA USING convert_to(content, 'UTF8'),
    ALTER COLUMN content SET COMPRESSION lz4;

-- SET COMPRESSION on a partitioned table does not reach its existing partitions (Postgres 17):
-- set it on each one.
DO $$
DECLARE
    partition REGCLASS;
BEGIN
    FOR partition IN
        SELECT inhrelid::regclass FROM pg_inherits WHERE inhparent = 'nodes'::regclass
    LOOP
        EXECUTE format('ALTER TABLE %s ALTER COLUMN content_text SET COMPRESSION lz4, '
                       'ALTER COLUMN content_bytes SET COMPRESSION lz4', partition);
    END LOOP;
    FOR partition IN
        SELECT inhrelid::regclass FROM pg_inherits WHERE inhparent = 'snapshots'::regclass
    LOOP
        EXECUTE format('ALTER TABLE %s ALTER COLUMN content SET COMPRESSION lz4', partition);
    END LOOP;
END
$$;
