# File Mover Reference

> **Status: implemented (music) at Phase 2c.** `conservatory-core/src/mover/`. This expands spec §5.4 and is the contract that subsystem builds against.

Moving the user's files is the headline risk: a move bug damages a real library (CLAUDE.md hard rule). Every relocation is a journaled **job** with a dry-run preview, an undo journal written *before* any file is touched, and crash-safe roll-forward replay. The journal lives in SQLite (migration `0002`); the file I/O runs off the single-writer worker.

## The job lifecycle

1. **Plan** (`mover::plan`, pure): render targets (Phase 2a) into a set of `MoveOp`s, then check for conflicts (duplicate targets, missing sources, existing destinations). A plan with any conflict is **refused** by `apply`: no silent overwrite or auto-rename.
2. **Journal** (`create_move_job`, one transaction): the job and all operations are written `pending`, durable via WAL, **before any file is touched**. This is the crash-safety record.
3. **Execute** (off-worker): for each operation, `fsops::relocate` moves the file, then `complete_operation` (one transaction) marks the op `done` and applies the DB path it implies (`tracks.file_path`, and `albums.folder_path` = the new parent).
4. **Finalize**: the job is set `completed`.

A job that can never roll forward (a source gone with nothing at its destination) would otherwise fail the recovery gate forever, blocking every later `import`/`organize`. The escape hatch (v0.1.19): `organize --jobs` lists every job with its state and applied/total operation counts (`journal::list_jobs`), and `organize --cancel-job <ID>` marks a stuck `in_progress` job `failed` (`mover::cancel`), which recovery then skips. Cancel touches no files and no DB paths; only an `in_progress` job can be cancelled, and `organize --undo <ID>` still reverts whatever operations the failed job had applied. Both surfaces deliberately run without the recovery gate.

## The crash-safety contract

The ordering is the guarantee:

1. Journal `pending` (committed) — before any file moves.
2. Move the file (`fsops::relocate`, idempotent).
3. `complete_operation` transaction — op `done` + DB path update.

A crash between (2) and (3) leaves the operation `pending` while the file is already at its target. On restart, `recover` (roll-forward) replays every `pending` op of every `in_progress` job; `relocate` sees the valid target and missing source and treats it as done, so only the DB is finalized. Recovery is idempotent and always drives a job to a consistent `completed` state. This is the spec §5.4 "journal written before the move, replayed on restart" guarantee.

Recovery completes the move the user asked for. Undo (`mover::undo`) works backward through each `done` operation, moves the file back or deletes its copy, and restores the pre-move DB path. It skips pending operations and already-undone jobs.

**Covers are the one deliberate exception to the journal:** the canonical `cover.jpg`/`cover.png` the post-move resync writes are derived data (always re-extractable from embedded art, `covers.rs`), synced idempotently so the trust-critical machinery stays untouched. That used to strand bytes: an undo moved the audio back but left the resync's covers in the now-abandoned folders (13 in the Phase 20 crash drill). Undo now prunes the canonical cover names from the destination folders no live album or book row still claims (`covers::prune_orphaned_covers`, best-effort like the resync itself: a prune failure never un-does the completed revert, and a folder a later job gave to another album keeps its cover). The empty directories themselves stay (the out-of-scope note below).

## The per-file primitive (`fsops`)

`relocate(src, dst, mode)`:
- same-filesystem `rename` (atomic) fast path, run with `RENAME_NOREPLACE`: a destination that exists — including one that appeared after the plan's existence check — fails the op with `AlreadyExists` instead of being silently replaced (kernels or filesystems without `renameat2` degrade to check-then-rename, which reopens only that narrow race);
- on a cross-device error (`EXDEV`), fall back to **copy → fsync → verify (size) → delete source** (Move) or keep source (Copy), via a same-dir temp file (`.conservatory-part`), modeled on Atrium's `write_atomic`. A replay that finds the destination already matching the source by size (the crash window between copy and source removal) finishes the move by dropping the source; a same-size match is the crate's idempotency discipline, as in `copy_one`;
- **idempotent**: `src` gone and a valid `dst` present is a no-op success (the op completed before a crash).

The undo retry (`revert`) is the one overwrite-allowed path: its own crash window (a cross-filesystem move-back interrupted between copy and source removal) leaves both copies in place, and the retry must complete over them. Forward moves never overwrite.

## Conflict policy

`apply` refuses the whole job if `plan` reports any conflict; nothing moves. Conflicts: a duplicate target across the batch, a missing source, or an existing destination. Music import commits its rows and the journal in one transaction. A conflict found before the journal is committed rolls back the rows. The user resolves the conflicts (re-tag, re-render) and re-runs. Sanitization and collision detection come from the Phase 2a path engine (`find_collisions`).

## Paths

The DB stores paths **relative** to the library root (the library stays relocatable); the journal stores **absolute** `src_path`/`dst_path` for direct filesystem ops. The root comes from the config (Phase 10) and is passed into the mover as a parameter.

## Books (Phase 7a-iii, migration `0012`)

Audiobooks are owned and moved like music, so they ride the same journal. A `move_operations` row carries one of two id sets: `track_id` + `album_id` (music) **or** `book_id` (audiobooks); the rest stay NULL. Completing a music op updates `tracks.file_path` + `albums.folder_path`; completing a book op updates `books.folder_path` and rewrites every `book_chapters` row of the book whose `file_path` matches the moved file. That last detail is the reason a book op matches chapters by **(`book_id`, old path)** rather than a chapter id: a single M4B backs many chapters, so the one moved file must rewrite all of them, while a per-chapter-file book rewrites exactly its one row. Move ops are therefore built **per unique physical file**, not per chapter. Undo runs the same logic in reverse (it swaps the from/to paths). `fsops`, the conflict policy, and roll-forward recovery are all media-agnostic and unchanged.

## Out of scope (for now)

Pruning directories left empty after a move/undo (harmless leftovers). (The import pipeline, the real `import`/`organize` verbs, and embedded-tag write-back all shipped; earlier versions of this list deferred them.)
