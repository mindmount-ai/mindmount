-- The Dropbox content hash replaces the plain SHA-256 as a file's identity: SHA-256 of each
-- 4 MiB block, then SHA-256 of the concatenated block digests. Content in object storage
-- keeps its block hashes next to its key (32 bytes per block, in order), so a delta write can
-- rehash only the blocks it changes. Inline content keeps none: its hash is computed from its
-- bytes. Postgres carries the checks of migration 0008 across the renames.

ALTER TABLE nodes RENAME COLUMN content_sha256 TO content_hash;
ALTER TABLE versions RENAME COLUMN content_sha256 TO content_hash;
ALTER TABLE changes RENAME COLUMN content_sha256 TO content_hash;

ALTER TABLE nodes
    ADD COLUMN content_blocks BYTEA,
    ADD CONSTRAINT nodes_content_blocks_follow_object_key
        CHECK ((object_key IS NULL) = (content_blocks IS NULL)),
    ADD CONSTRAINT nodes_content_blocks_match_size
        CHECK (content_blocks IS NULL
               OR octet_length(content_blocks) = 32 * ((size_bytes + 4194303) / 4194304));

ALTER TABLE versions
    ADD COLUMN content_blocks BYTEA,
    ADD CONSTRAINT versions_content_blocks_follow_object_key
        CHECK ((object_key IS NULL) = (content_blocks IS NULL)),
    ADD CONSTRAINT versions_content_blocks_match_size
        CHECK (content_blocks IS NULL
               OR octet_length(content_blocks) = 32 * ((size_bytes + 4194303) / 4194304));
