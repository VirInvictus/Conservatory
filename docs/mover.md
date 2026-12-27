# File Mover Reference

> **Status: implemented (music) at Phase 2c.** `conservatory-core/src/mover/`. This expands spec §5.4 and is the contract that subsystem builds against.

Moving the user's files is the headline risk: a move bug damages a real library (AGENTS.md hard rule). Every relocation is a journaled **job** with a dry-run preview, an undo journal written *before* any file is touched, and crash-safe roll-forward replay. The journal lives in SQLite (migrations `0002`, `0012`, and `0023`); the file I/O runs off the single-writer worker.

## The job lifecycle

1. **Plan** (`mover::plan`, pure): render targets (Phase 2a) into a set of `MoveOp`s, then check for conflicts (duplicate targets, missing sources, existing destinations). A plan with any conflict is **refused** by `apply`: no silent overwrite or auto-rename.
2. **Journal** (`create_move_job`, one transaction): the job and all operations are written `pending`, durable via WAL, **before any file is touched**. This is the crash-safety record.
3. **Execute** (off-worker): for each operation, `fsops::relocate_step` moves the file, then `complete_operation` (one transaction) marks the op `done` and applies the DB path it implies (`tracks.file_path`, and `albums.folder_path` = the new parent).
4. **Finalize**: the job is set `completed`.

A job that can never roll forward (a source gone with nothing at its destination) would otherwise fail the recovery gate forever, blocking every later `import`/`organize`. The escape hatch (v0.1.19): `organize --jobs` lists every job with its state and applied/total operation counts (`journal::list_jobs`), and `organize --cancel-job <ID>` marks a stuck `in_progress` job `failed` (`mover::cancel`), which recovery then skips. Cancel touches no files and no DB paths; only an `in_progress` job can be cancelled, and `organize --undo <ID>` still reverts whatever operations the failed job had applied. Both surfaces deliberately run without the recovery gate.

## The crash-safety contract

The ordering is the guarantee:

1. Journal `pending` (committed), before any file moves.
2. Move the file (`fsops::relocate_step`, idempotent).
3. `complete_operation` transaction: op `done`, file identity, DB path update.

A crash between (2) and (3) leaves the operation `pending` while the file is already at its target. On restart, `recover` (roll-forward) replays every `pending` op of every `in_progress` job; `relocate_step` finds the source gone and a target its record vouches for, and treats it as done, so only the DB is finalized. Recovery is idempotent and drives a job to a consistent `completed` state, or stops with both files intact. This is the spec §5.4 "journal written before the move, replayed on restart" guarantee.

Recovery completes the move the user asked for. Undo (`mover::undo`) works backward through each `done` operation, moves the file back or deletes its copy, and restores the pre-move DB path. It skips pending operations and already-undone jobs.

**Covers are the one deliberate exception to the journal:** the canonical `cover.jpg`/`cover.png` the post-move resync writes are derived data (always re-extractable from embedded art, `covers.rs`), synced idempotently so the trust-critical machinery stays untouched. That used to strand bytes: an undo moved the audio back but left the resync's covers in the now-abandoned folders (13 in the Phase 20 crash drill). Undo now prunes the canonical cover names from the destination folders no live album or book row still claims (`covers::prune_orphaned_covers`, best-effort like the resync itself: a prune failure never un-does the completed revert, and a folder a later job gave to another album keeps its cover). The empty directories themselves stay (the out-of-scope note below).

## File identity (migration `0023`)

A path and a length do not prove that a file is the one a job moved, so each operation journals the file it carries (`mover::identity::FileIdentity`): size, mtime, inode, and birth time when the job is written, and SHA-256 once the operation has to copy or compare bytes. After the operation is done, the record describes the file at its destination.

- **Same file:** matching birth time and inode. This survives a rename and an in-place tag edit, and it costs one `stat`. Where a filesystem invents inode numbers per mount, matching size and mtime stand in for the inode. Without a birth time, nothing may have changed at all.
- **Same bytes:** a matching SHA-256. This is the only proof accepted before a copy is called complete or a copied file is deleted.

A digest is journaled *before* the bytes it describes are copied, so a crash after the source is removed can still be recognised. `NULL` columns mean the operation predates the migration. The mover treats that as unknown: it compares both files when both exist, and refuses when it would have to guess.

When Conservatory itself rewrites a managed file (tag write-back, ReplayGain, APE strip), `mover::refresh_identity` updates the record. An edit by another program does not.

## The per-file primitive (`fsops`)

`relocate_step(src, dst, mode, recorded)`:
- same-filesystem `rename` (atomic) fast path, run with `RENAME_NOREPLACE`: a destination that exists, including one that appeared after the plan's existence check, fails the op instead of being replaced. Where `renameat2` or the flag is unsupported, a hard link followed by unlinking the source gives the same guarantee. A filesystem with neither gets a refusal;
- on a cross-device error (`EXDEV`): **journal the digest → copy to a same-dir temp file (`.conservatory-part`) → fsync → read back and compare → publish without replacing → fsync the directory → delete the source** (Copy stops before the last step). A source that changes on the way publishes nothing;
- **idempotent**: with `src` gone, a `dst` that the record vouches for is a completed move. With both present, a `dst` with the recorded bytes is the finished copy of an interrupted run. Anything else is refused and both files stay.

`revert_step` is the undo. It never overwrites a file at the source path. If both paths hold the same bytes (a move-back that crashed before dropping the managed copy), it finishes the job. For a copy, it deletes the destination only if the bytes match.

`mover::undo` does not stop at a refused or missing file. It leaves that file and its DB path as they are, reverts the rest, and returns `Error::UndoHeld` with a reason per file. The job keeps its state, so running the undo again retries only what was held. `recover` does stop at a refusal: the job stays `in_progress` until the file is dealt with or the job is cancelled.

## Conflict policy

`apply` refuses the whole job if `plan` reports any conflict; nothing moves. Conflicts: a duplicate target across the batch, a missing source, or an existing destination. Music import commits its rows and the journal in one transaction. A conflict found before the journal is committed rolls back the rows. The user resolves the conflicts (re-tag, re-render) and re-runs. Sanitization and collision detection come from the Phase 2a path engine (`find_collisions`).

## Paths

The DB stores paths **relative** to the library root (the library stays relocatable); the journal stores **absolute** `src_path`/`dst_path` for direct filesystem ops. The root comes from the config (Phase 10) and is passed into the mover as a parameter.

## Books (Phase 7a-iii, migration `0012`)

Audiobooks are owned and moved like music, so they ride the same journal. A `move_operations` row carries one of two id sets: `track_id` + `album_id` (music) **or** `book_id` (audiobooks); the rest stay NULL. Completing a music op updates `tracks.file_path` + `albums.folder_path`; completing a book op updates `books.folder_path` and rewrites every `book_chapters` row of the book whose `file_path` matches the moved file. That last detail is the reason a book op matches chapters by **(`book_id`, old path)** rather than a chapter id: a single M4B backs many chapters, so the one moved file must rewrite all of them, while a per-chapter-file book rewrites exactly its one row. Move ops are therefore built **per unique physical file**, not per chapter. Undo runs the same logic in reverse (it swaps the from/to paths). `fsops`, the conflict policy, and roll-forward recovery are all media-agnostic and unchanged.

## Out of scope (for now)

Pruning directories left empty after a move/undo (harmless leftovers). (The import pipeline, the real `import`/`organize` verbs, and embedded-tag write-back all shipped; earlier versions of this list deferred them.)
