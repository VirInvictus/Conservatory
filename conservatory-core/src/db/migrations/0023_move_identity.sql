-- 0023_move_identity.sql: evidence for each journaled move (issue #64, spec §5.4,
-- docs/mover.md).
--
-- A move operation recorded only its paths, so replay and undo had to accept
-- whatever file sat at them. These columns record the file the operation
-- carries: its source when the job is journaled, its destination once the
-- operation is done. file_sha256 is filled in only when an operation copies
-- bytes; a rename keeps the inode and birth time.
--
-- All nullable. NULL means the operation was journaled before this migration,
-- which the mover treats as unknown rather than as a match.
ALTER TABLE move_operations ADD COLUMN file_size INTEGER;      -- bytes
ALTER TABLE move_operations ADD COLUMN file_mtime_ns INTEGER;  -- unix nanoseconds
ALTER TABLE move_operations ADD COLUMN file_ino INTEGER;
ALTER TABLE move_operations ADD COLUMN file_btime_ns INTEGER;  -- NULL where the filesystem has no birth time
ALTER TABLE move_operations ADD COLUMN file_sha256 TEXT;       -- lowercase hex

-- A write to a managed file looks up the operation that put it there.
CREATE INDEX idx_move_ops_dst ON move_operations(dst_path);
