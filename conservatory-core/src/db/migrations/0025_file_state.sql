-- 0025_file_state.sql: the file each track row was last read from (issue #51).
--
-- `update` compares these with the file on disk and re-reads the tags only when
-- one of them differs. NULL means no state was recorded: rows from before this
-- migration, and files Conservatory rewrote while an outside edit was pending.
ALTER TABLE tracks ADD COLUMN file_size INTEGER;
ALTER TABLE tracks ADD COLUMN file_mtime_ns INTEGER;
