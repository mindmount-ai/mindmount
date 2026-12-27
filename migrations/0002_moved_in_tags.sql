-- The ETags of files renamed over this file, which name its content too: a program that still
-- has such a file open sends them. They count only while `version` is `moved_in_version`, so the
-- file's next write ends them.
ALTER TABLE nodes
    ADD COLUMN moved_in_tags    TEXT[],
    ADD COLUMN moved_in_version BIGINT;
