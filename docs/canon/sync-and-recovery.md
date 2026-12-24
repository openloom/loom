# In-Place Directory Sync and Crash Recovery

*Authoritative present-tense reference for `loom sync` and `loom recover`
(originating in [RFC 0003](../rfcs/0003-sync-and-crash-recovery.md),
implemented in `src/fs_meta.rs`, `src/journal.rs`, and `src/sync.rs`).*

## Contract

`loom sync <dir> [--name <tag>] [--allow-lossy-metadata]` guarantees a
verified, crash-recoverable round trip of a local quiescent directory through
`~/.loom/store/v1/` into ordinary independent files. Disk space savings via CoW
cloning and chunk deduplication are an observed outcome, never promised
unconditionally across filesystems.

## Preconditions and Three-Class Metadata Boundary

Before modifying `<dir>`, `loom sync` refuses to proceed when the target is:
- A non-directory, symlink, filesystem root, mount point, non-local filesystem
  (NFS/SMB/remote), directory overlapping `~/.loom/store`, directory containing
  a nested mount, or any directory containing Loom's own current working
  directory (`loom sync .`).
- A tree with structural conflicts that `--allow-lossy-metadata` cannot
  override: hardlinked regular files (`nlink > 1`, where replacing one pathname
  would sever its link to the others), special files (FIFOs/sockets/devices),
  `setuid`/`setgid`/`sticky`, non-writable/non-searchable directories
  (`mode & 0o700 != 0o700`), unreadable files, macOS immutable/append BSD flags
  (`UF_IMMUTABLE`/`SF_IMMUTABLE`/`UF_APPEND`/`SF_APPEND`), and Linux
  `FS_IOC_GETFLAGS` (`FS_IMMUTABLE_FL`/`FS_APPEND_FL`).

Non-canonical host metadata follows the tentative three-class boundary:
- **Class 1 (ignored automatically):** `mtime`, `uid`/`gid`, inode identity,
  macOS `com.apple.provenance` & `com.apple.macl`, and ambient default Linux
  `security.selinux`.
- **Class 2 (refused unless `--allow-lossy-metadata`):**
  `com.apple.quarantine`, `security.capability`, `security.*`, POSIX/NFSv4/macOS
  extended ACLs, and owner-restricted Unix file/directory modes (e.g., `0o600`,
  `0o700`) that would widen under the active `umask`.
- **Class 3 (refused unless `--allow-lossy-metadata`):** `user.*` xattrs,
  `com.apple.FinderInfo`, `com.apple.ResourceFork`, Windows alternate data
  streams, and unrecognized xattrs.

Every dropped Class 2/3 item under `--allow-lossy-metadata` is emitted as a
structured warning (logged to `stderr` by the CLI) before staging begins.

## Quiescence, Commit-Before-Touch, & Swap Protocol

1. **Three-stage quiescence detection:** `O_NOFOLLOW` handle-relative open +
   pre-read `FileIdentity`, post-read handle & path identity re-verification,
   and a full final rescan immediately before swap. Any mutation aborts cleanly
   leaving `<dir>` untouched and releasing any `'reserved'` pin.
2. **Strict 4-step commit-before-touch:**
   1. Write & verify chunks (`BlobStore::put_if_absent`).
   2. Write & barrier-sync `snapshots/<snapshot_id>.meta` (including any
      `{name, state: "reserved", op_uuid}` pin).
   3. Write & barrier-sync `journal/<op-uuid>.loom-journal` (framed with
      leading `blake3:<64-hex>\n`, `phase = "preparing"`,
      `allow_lossy_metadata`).
   4. Commit `catalog.sqlite` (`origin = 'local_sync'`, `pins.state =
      'reserved'`).
3. **Pre-flight space guardrail & sibling staging:** Verify available space on
   `parent(<dir>)` >= `logical_bytes + 5% + 64 KiB` (`statvfs`), create
   `.loom-stage-<op-uuid>` in `parent(<dir>)`, persist `stage_identity` +
   `phase = "staging"`, materialize with full digest verification (including
   cloned single-chunk files), `fsync` staged files/subdirs, and barrier-sync
   `stage_path` and `parent`.
4. **Swap:**
   - **Path A (`AtomicExchange`):** `renameatx_np(RENAME_SWAP)` on macOS or
     `renameat2(RENAME_EXCHANGE)` on Linux. On unsupported errno (`ENOTSUP`,
     `EOPNOTSUPP`, `ENOSYS`, `EINVAL`, `EXDEV`), atomically rewrites
     `swap_strategy = "two_rename_posix"` and `backup_name =
     ".loom-backup-<op-uuid>"` in `.loom-journal` before falling back to Path B.
   - **Path B (`TwoRenamePosix`):** `rename_noreplace` (`RENAME_EXCL` /
     `RENAME_NOREPLACE`) `target -> backup`, persist `orig_moved_to_backup`,
     `rename_noreplace` `stage -> target` (rolling back `backup -> target` and
     cleaning up stage/pin/meta/journal on error).
5. **Post-swap finalization & backup cleanup:** Promote `'reserved'` pin (`.meta`
   first, then SQLite) for `--name <tag>`, verify backup `B` is unchanged
   (`TreeDigest(B) == root_tree_digest` honoring `allow_lossy_metadata`),
   persist `phase = "cleaning_backup"`, delete `B`, barrier-sync `parent`, unlink
   temporary `.meta` for unnamed syncs, delete `.loom-journal`, and run
   opportunistic auto-GC under the held `LOCK_EX`.

## Identity-Based Recovery State Machine (`loom recover`)

Recovery classifies actual filesystem slot identities (`target`, `stage`,
`backup` against recorded `parent_identity`, `source_identity`,
`stage_identity`) rather than trusting stale `phase` strings:

- **State 1 (Original intact):** Cleans owned `stage` (or empty `stage` via
  non-recursive `rmdir` if killed between `mkdir` and `phase = "staging"`),
  releases `'reserved'` pin, removes temporary `.meta` and journal.
- **State 2 (Original missing, backup intact — Path B):** Restores `backup ->
  target`, verifies `source_identity`, cleans owned `stage`, releases pin/meta/journal.
- **State 3a (Stage installed, pre-cleanup):** Re-verifies `T` *only* if
  `phase ∈ {"preparing", "staging"}` (post-swap user edits after `phase =
  "staged"` do not trigger false State 4); verifies backup `B` unchanged
  (converting any error into State 4); finalizes catalog/pin idempotently;
  deletes `B`, temporary `.meta`, and journal.
- **State 3b (`phase == "cleaning_backup"`):** Still verifies `T == Stage` and
  `B ∈ {Source, Absent}` (entering State 4 immediately on any mismatch—never
  falling through to States 1–3a), resumes backup deletion, and cleans journal.
- **State 4 (Ambiguous — including corrupt journal or `op_uuid != filename stem`):**
  Preserves every directory, keeps the snapshot & `'reserved'` pin locked, and
  requires manual resolution followed by `loom recover --ack-manual <op-uuid>`
  (which validates UUID syntax, refuses States 1–3, releases `'reserved'` pin,
  unlinks unpinned `.meta`, and removes the journal).

Automatic startup recovery logs a concise `stderr` notice for States 1–3 and
blocks mutating commands on State 4; `loom recover --dry-run` runs under
`LOCK_SH`.
