---
stage: idea
axioms:
  - ax:independence-over-aliasing
  - ax:explicit-durability-boundaries
  - ax:portability-and-reality-first
---

# RFC: In-Place Directory Sync and Crash Recovery

## Summary

Specify the exact safety, quiescence, journaled swap, crash-recovery, and
telemetry contract for `loom sync <dir> [--name <tag>]` across POSIX and
Windows.

## Motivation

`loom sync` is the riskiest operation in the MAP: it ingests a local directory
into the chunk store and replaces that directory with a reified copy from the
store. If interrupted mid-swap, run against a live mutating directory, staged
across filesystems (`EXDEV`), or blocked by Windows file handles, a naive
implementation can destroy a user's only copy of their data.

## Rough Direction

- **Honest contract:** *A verified, crash-recoverable round trip into ordinary
  independent files is a guarantee; saved disk space is an observed outcome.*
- **Fail-closed preconditions:** Require a trusted, quiescent, local non-root
  directory outside `~/.loom/store`. Reject nested mounts, hardlinked regular
  files (`nlink > 1`), FIFOs/sockets/devices, unsupported ACLs/xattrs/ADS/
  reparse points, and unrepresentable permissions.
- **Quiescence detection:** No-follow traversal, before/after file identity &
  stat checks, and a full final rescan before touching the original; abort
  cleanly on any detected mutation.
- **Commit before touch:** Write chunks, commit a durable snapshot ID +
  checksummed `snapshots/<id>.meta` export (and reserve any optional tag)
  before modifying `<dir>`.
- **Sibling staging + journaled swap:** Stage the verified tree alongside
  `<dir>` on the same volume, fsync files and directories, persist a recovery
  journal (operation UUID, parent/source/stage identities, root digest, tag,
  sibling names), then swap (`orig -> backup`, `stage -> orig`; atomic exchange
  where available, `MoveFileExW` same-volume write-through on Windows with clean
  rollback on sharing violations).
- **Identity-based crash recovery:** Inspect actual filesystem identities rather
  than trusting stale journal state: original intact -> abort; missing + backup
  -> restore; verified stage installed -> finish commit and delete backup only
  after unchanged verification; ambiguous -> preserve everything and report
  exact paths.
- **Honest telemetry:** Print snapshot/tag, logical/new/reused bytes, clone vs.
  copy vs. stream-assembled counts/bytes, elapsed time, and pending cleanup—
  never inferred physical disk savings.

## Unresolved Questions

- **Before Stage 2:** Exact boundary between process-crash recovery guarantees
  and platform-specific power-loss guarantees (fsync/dirsync semantics on APFS,
  ext4, Btrfs, NTFS, ReFS).
- **Before Stage 2:** How `loom recover` (and automatic startup recovery on the
  next `loom` invocation) exposes ambiguous states and pending backup cleanup.
- **Before Stage 2:** Whether `loom sync` should accept an explicit
  `--allow-lossy-metadata` opt-in for directories with benign xattrs (like
  macOS `com.apple.quarantine` / `com.apple.FinderInfo`), or reject all xattrs
  strictly in v1.

