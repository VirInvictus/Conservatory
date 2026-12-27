-- 0024_verify_evidence.sql: what a cached verdict rests on (issue #65, spec §8).
--
-- The cache keyed a verdict on size and whole-second mtime, so an edit that kept
-- both could reuse the old answer, and so could a different decoder version.
-- Nanosecond mtime plus ctime (which a program cannot set back) close the first
-- gap; tool, version, and check profile close the second.
--
-- sha256 makes the row a receipt: the digest of exactly the bytes the decoder
-- read, written only when receipts were asked for. Rows from before this
-- migration have NULLs here and are always checked again.
ALTER TABLE verify_results ADD COLUMN file_mtime_ns INTEGER;
ALTER TABLE verify_results ADD COLUMN file_ctime_ns INTEGER;
ALTER TABLE verify_results ADD COLUMN tool TEXT;
ALTER TABLE verify_results ADD COLUMN tool_version TEXT;
ALTER TABLE verify_results ADD COLUMN profile TEXT;
ALTER TABLE verify_results ADD COLUMN sha256 TEXT;
