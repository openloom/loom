---
stage: proposal
axioms:
  - ax:independence-over-aliasing
  - ax:explicit-durability-boundaries
  - ax:portability-and-reality-first
requires:
  - 0001 >= accepted
  - 0002 >= accepted
---

# RFC 0003: In-Place Directory Sync and Crash Recovery

## Summary

This RFC specifies the CLI contract, fail-closed preconditions, quiescence
detection protocol, commit-before-touch durability boundary, same-volume
sibling staging, journaled swap protocol, identity-based crash recovery state
machine (`loom recover` and automatic startup checks), honest telemetry, and
failure-injection verification matrix for `loom sync <dir> [--name <tag>]`
across Linux, macOS, and Windows. Building on the canonical Merkle identity of
RFC 0001 and the local chunk store and catalog of RFC 0002, `loom sync` offers
one hard guarantee: **a verified, crash-recoverable round trip of `<dir>`
through `~/.loom/store/v1/` into ordinary, mutable, independent files**. Saved
disk space via copy-on-write (CoW) cloning or deduplication is an observed
outcome, never an unconditional promise.

## Motivation

`loom sync` is the riskiest operation in Loom's Minimum Adoptable Product
(MAP). Unlike `loom ingest` (which only reads a directory into the store) or
`loom checkout` (which materializes into a fresh target path), `loom sync`
ingests a local directory and replaces that directory **in place** with a
reified copy from `~/.loom/store/v1/`.

The directory passed to `loom sync` is often durable local state that exists
nowhere else: a freshly compiled toolchain, a local build artifact tree, or an
unpushed dataset (`ax:explicit-durability-boundaries`). Replacing it in place
is appealing because it lets a developer bring an existing directory under
Loom's content-addressed storage, verify that the stored Merkle tree round-trips
bit-for-bit, and—where the underlying filesystem supports CoW reflinks and
files fit in single chunks—share physical extents with the store while keeping
ordinary, independently mutable files (`ax:independence-over-aliasing`).

A naive in-place sync can silently destroy a user's only copy of their data in
at least six well-known ways:

1. **Mid-swap process crash (`SIGKILL`, OOM, power cut):** Moving or deleting
   `<dir>` before the replacement tree is fully staged, verified, and durably
   committed leaves `<dir>` missing, half-written, or orphaned under a
   temporary name.
2. **Concurrent live mutation:** Running `sync` while a compiler, IDE indexer,
   or background watcher is actively writing into `<dir>` can ingest torn file
   contents or silently overwrite edits made after ingest finished.
3. **Cross-volume staging (`EXDEV`):** Staging the replacement tree inside
   `~/.loom/store/v1/tmp/` when `<dir>` lives on another mount, external APFS
   volume, or Windows Dev Drive makes atomic rename impossible and tempts
   implementations into non-atomic cross-device copies directly over `<dir>`.
4. **Silent metadata loss:** Swallowing hardlinks (`nlink > 1`), nested mounts,
   FIFOs or sockets, ACLs, extended attributes, Windows Alternate Data Streams
   (ADS), or reparse points silently corrupts directories that merely looked
   like ordinary file trees.
5. **Windows file-handle contention:** An open handle inside `<dir>`—from an
   open shell `cd`'d into `<dir>`, an editor, Explorer, or real-time antivirus
   scanning—causes `MoveFileExW` to fail with `ERROR_SHARING_VIOLATION` or
   `ERROR_ACCESS_DENIED`. Without strict rollback and identity-based recovery,
   the directory can be left renamed to a hidden backup path.
6. **Dishonest space accounting:** Claiming "Saved 1.8 GiB on disk" when
   multi-chunk files were stream-assembled as independent copies or when the
   filesystem lacks CoW support (`ext4`, `NTFS`) misleads users about actual
   volume consumption.

RFC 0003 addresses all six failure modes directly by making safety invariants
explicit, failing closed before touching `<dir>`, inspecting live filesystem
identities rather than trusting stale journal phase strings, and reporting
only directly observed operations.

## Guide-Level Explanation

### The Honest Product Contract

`loom sync` splits its behavior into a **guarantee** and an **observed
outcome**:

- **Guaranteed:** Every completed `loom sync <dir>` commits a durable,
  verified snapshot in `~/.loom/store/v1/` before `<dir>` is touched, replaces
  `<dir>` with an ordinary, mutable, independent file tree verified against the
  committed `root_tree_digest`, and recovers cleanly from any process crash at
  any syscall or database boundary.
- **Observed outcome (never promised unconditionally):** Lower physical disk
  consumption through chunk deduplication across versions in the store and OS
  CoW cloning (`reflink`) for single-chunk files on filesystems that support it
  (APFS, Btrfs, XFS with reflink, Windows ReFS). On non-CoW filesystems (ext4,
  NTFS) or for multi-chunk files stream-assembled from FastCDC chunks, `<dir>`
  consumes ordinary independent blocks while still benefiting from chunk-level
  deduplication inside the store.

### Walkthrough: `loom sync ./artifacts --name v1`

Suppose a developer has a local build output directory `./artifacts` containing
312 small headers and scripts (`<= 128 KiB`), 18 single-chunk tools, and 4
large multi-chunk shared libraries totaling 48.2 MiB. They run:

```sh
loom sync ./artifacts --name v1
```

Loom executes five distinct phases, keeping `./artifacts` completely untouched
through the end of Phase 3:

1. **Preconditions and quiescence-checked ingest (read-only on `<dir>`):**
   Loom acquires the exclusive store lock (`~/.loom/store/v1/lock`), checks for
   any interrupted recovery journals first, and verifies that `./artifacts` is
   a local, non-root real directory outside `~/.loom/store` with a writable
   parent. Walking `./artifacts` without following symlinks, Loom rejects
   nested mounts, hardlinked regular files (`nlink > 1`), special files,
   unsupported ACLs/xattrs/ADS/reparse points, and unrepresentable permissions.
   For each regular file, Loom captures its pre-read OS identity and stat
   metadata, streams its bytes through FastCDC v2020 and BLAKE3 (never `mmap`),
   and re-checks its identity immediately after EOF to catch mid-read writes.

2. **Commit before touch:**
   Loom writes new chunks atomically into `~/.loom/store/v1/chunks/` and
   commits the canonical `ChunkMap` and bottom-up `Tree` objects (RFC 0001)
   along with a new durable snapshot record (`snap_01J...`) into
   `catalog.sqlite` (`WAL`, `synchronous=FULL`). Before moving on, Loom writes
   and fsyncs the independent checksummed export
   `~/.loom/store/v1/snapshots/snap_01J....meta` (RFC 0002) and reserves the
   unique tag `v1` in a `reserved` state tied to this operation's UUID. Even if
   the machine loses power at this exact instant, the snapshot is durably saved
   and `./artifacts` has not been modified by a single byte.

3. **Same-volume sibling staging and verification:**
   Loom creates an empty sibling directory `./.loom-stage-<op-uuid>` in
   `./artifacts`'s parent directory—guaranteeing the same filesystem/volume and
   eliminating `EXDEV`. Loom immediately records the operation's identities
   (parent, original `./artifacts`, and `./.loom-stage-<op-uuid>`) in a
   checksummed recovery journal `~/.loom/store/v1/journal/<op-uuid>.json`. It
   then materializes the committed `root_tree_digest` into
   `./.loom-stage-<op-uuid>`: single-chunk files attempt CoW cloning via
   `BlobStore::try_clone_into` (falling back to verified copies), while the 4
   multi-chunk shared libraries stream-assemble directly from chunks. Loom
   verifies every staged file against the committed digests and fsyncs all
   staged files and directories.

4. **Final quiescence rescan and journaled swap:**
   Immediately before touching `./artifacts`, Loom performs a full no-follow
   rescan of `./artifacts` to confirm that no file was added, removed, or
   modified while staging was running. If anything changed, Loom deletes
   `./.loom-stage-<op-uuid>`, releases the `v1` tag reservation, clears the
   journal, and exits cleanly—leaving the user's newly edited `./artifacts`
   intact. Otherwise, Loom persists `phase = "staged"` to the journal and swaps
   `./artifacts` with `./.loom-stage-<op-uuid>`:
   - On Linux and macOS filesystems supporting atomic directory exchange
     (`renameat2(RENAME_EXCHANGE)` / `renamex_np(RENAME_SWAP)`), the swap
     happens in a single atomic kernel operation with zero visibility gap.
   - On Windows and POSIX filesystems without atomic exchange, Loom executes a
     journaled two-rename sequence: `./artifacts` -> `./.loom-backup-<op-uuid>`
     (persist journal + sync parent), then `./.loom-stage-<op-uuid>` ->
     `./artifacts` (persist journal + sync parent).

5. **Finalize, verify backup, clean up, and report honest telemetry:**
   Once the verified stage directory is installed at `./artifacts`, Loom
   promotes the reserved tag `v1` to `active` in `catalog.sqlite`, verifies
   that the backup directory still matches the recorded original identity and
   is unchanged, transitions the journal to backup cleanup, removes the backup
   directory, syncs the parent directory, and deletes the journal file.

Loom prints observed facts—never guessed physical disk savings:

```text
Synced ./artifacts -> snapshot snap_01J9K7P2M4Q8R1S3T5V7W9X0Y2 (tag: v1)
  tree:       b3:9a4f1c8e2d70...
  store:      48.2 MiB logical | 6.4 MiB new (19 chunks) | 41.8 MiB reused (94 chunks)
  reified:    330 cloned (11.6 MiB) | 0 copied (0 B) | 4 stream-assembled (36.6 MiB)
  cleanup:    complete
  elapsed:    0.84s
```

On an ext4 or NTFS volume where CoW cloning is unavailable, the `reified:` line
honestly shifts to `0 cloned (0 B) | 330 copied (11.6 MiB) | 4 stream-assembled
(36.6 MiB)`.

### Walkthrough: When `SIGKILL` Hits Mid-Swap

Now trace what happens when the same command is killed by `SIGKILL` (or an OOM
killer) right after `./artifacts` was renamed to `./.loom-backup-<op-uuid>` on
a two-rename platform, and **before** `./.loom-stage-<op-uuid>` could be
renamed into `./artifacts`.

At that moment:
- `./artifacts` does not exist.
- `./.loom-backup-<op-uuid>` holds the user's untouched original directory.
- `./.loom-stage-<op-uuid>` holds the verified replacement tree.
- `~/.loom/store/v1/journal/<op-uuid>.json` still exists (and its recorded
  `phase` may even still say `"staged"` if the kill arrived between the rename
  syscall and the journal write).

When the user next runs `loom recover`—or any mutating `loom` command such as
`loom sync` or `loom gc`—Loom runs its automatic startup recovery check before
doing anything else:

1. Loom reads `~/.loom/store/v1/journal/<op-uuid>.json`, verifies its leading
   `blake3` integrity checksum, and confirms the parent directory still matches
   `parent_identity`.
2. **Crucially, Loom does not trust `phase = "staged"`.** It inspects the live
   filesystem identities at `./artifacts`, `./.loom-backup-<op-uuid>`, and
   `./.loom-stage-<op-uuid>`.
3. Seeing that `./artifacts` is absent while `./.loom-backup-<op-uuid>` matches
   `source_identity`, Loom classifies the operation as **State 2 (Original
   Missing, Backup Intact)**:
   - It renames `./.loom-backup-<op-uuid>` back to `./artifacts` and fsyncs the
     parent directory.
   - It verifies `./.loom-stage-<op-uuid>` matches `stage_identity`, deletes
     it safely without following symlinks, and fsyncs the parent directory.
   - It releases the uncommitted `v1` tag reservation (leaving the durable
     snapshot `snap_01J...` safely preserved in the store) and removes the
     journal file.
   - It prints a clear summary explaining that `./artifacts` was restored to
     its exact pre-sync state and that `loom sync ./artifacts --name v1` can be
     re-run cleanly.

If instead `SIGKILL` hit *after* the swap succeeded (`./artifacts` already
matches `stage_identity` and passes `root_tree_digest` verification) but before
tag finalization and backup deletion, recovery classifies **State 3 (Verified
Stage Installed)**: it finishes activating tag `v1`, verifies the backup is the
owned original and unchanged, deletes the backup, and clears the journal.

If a user manually intervened before running `loom`—for example, creating a
brand-new `./artifacts` directory themselves while `.loom-backup-<op-uuid>` was
still present—recovery observes an unknown directory identity at `./artifacts`
and enters **State 4 (Ambiguous)**. Loom touches nothing, deletes nothing,
keeps the snapshot pinned against GC, and prints the exact paths, identities,
and safe inspection steps.

### Mental Model: Four Rules That Make `sync` Safe

1. **Commit before touch:** Never rename or alter `<dir>` until all chunks,
   canonical `Tree`/`ChunkMap` objects, the SQLite snapshot record, and the
   independent `snapshots/<id>.meta` export are durably on disk.
2. **Stay on the same volume:** Always stage in `<dir>`'s parent directory so
   the swap is a local metadata rename, never a cross-device copy.
3. **Inspect live identities, not stale phase strings:** Filesystem renames and
   journal writes cannot be one ACID transaction; recovery therefore decides
   what happened by reading OS directory identities on disk.
4. **Preserve everything on ambiguity:** Whenever live state does not cleanly
   match a known safe transition, stop immediately, protect GC roots, and show
   the user the exact paths.

## Reference-Level Explanation

### 1. CLI Contract and Startup Recovery

#### `loom sync <dir> [--name <tag>]`

- **`<dir>` (required):** Path to an existing local directory to ingest and
  replace in place. Leading/trailing slashes are normalized, and the final path
  component is inspected with a non-following `lstat`/reparse check so a
  symlink pointing to a directory is rejected rather than replaced.
- **`--name <tag>` (optional):** Attaches a unique human-readable tag to the
  committed snapshot upon successful installation. Tag names must conform to
  RFC 0002's tag syntax (non-empty UTF-8, no whitespace, no `:`, no path
  separators). If `<tag>` already exists as an `active` or `reserved` tag in
  `catalog.sqlite`, `loom sync` fails closed before reading `<dir>`.
- **Exit semantics:** Distinct non-zero exit classes allow scripts and CI to
  differentiate clean aborts where `<dir>` is guaranteed untouched (precondition
  failure, tag collision, quiescence violation, pre-swap `ENOSPC`, pre-swap
  Windows sharing violation) from states requiring operator attention
  (ambiguous recovery state, post-swap deferred cleanup warning). All failure
  modes emit structured `miette` diagnostics containing the exact offending
  path, observed condition, confirmation of whether `<dir>` was modified, and
  concrete remediation steps.

#### `loom recover [--dry-run] [--op <uuid>]`

- Scans `~/.loom/store/v1/journal/` for pending `*.json` recovery journals
  (ordered by `op_uuid` timestamp, or filtered to `--op <uuid>`).
- With `--dry-run`, acquires a shared store lock, inspects live filesystem
  identities for each journal, classifies it into State 1–4, and prints the
  exact action Loom would take without mutating any file or catalog row.
- Without `--dry-run`, acquires the exclusive store lock and executes the
  identity-based recovery state machine (Section 10) for every unambiguous
  journal (States 1–3), halting with a detailed `miette` diagnostic on any
  State 4 (Ambiguous) journal.

#### Automatic Startup Recovery Check

- **Mutating commands** (`sync`, `ingest`, `checkout`, `gc`, `forget`, `rm`):
  Before performing their own work, acquire the exclusive store lock and check
  `~/.loom/store/v1/journal/`.
  - If any journal is in State 4 (Ambiguous), the command refuses to proceed
    and prints the `loom recover` diagnostic report. This guarantees `loom gc`
    and subsequent `loom sync` invocations never run against an unresolved
    ambiguous state.
  - For journals in States 1–3, startup recovery executes the deterministic
    transition automatically and logs a concise notice to `stderr` describing
    what was recovered. If a recovered operation targeted the same `<dir>`
    currently being passed to `loom sync` and rolled back (State 1 or 2), Loom
    proceeds cleanly with the new `loom sync` against the restored original.
- **Read-only commands** (`status`, `list`, `inspect`, `verify`): Check
  `~/.loom/store/v1/journal/` without mutating disk or catalog state; if any
  journal exists, print a prominent warning to `stderr` instructing the user to
  run `loom recover`.

### 2. Store Locking and GC Coordination

In MAP, `loom sync` holds an **exclusive** OS lock (`fs4` `flock` / Windows
`LockFileEx`) on `~/.loom/store/v1/lock` (RFC 0002) for the duration of the
operation. This prevents concurrent `loom gc`, concurrent `loom sync`, or
competing mutators from racing on the store or on tag reservations within live
processes.

Across process crashes, GC safety is enforced by two layers:

1. **Committed durable snapshot:** Because commit-before-touch commits the
   snapshot record in `catalog.sqlite` and exports `snapshots/<id>.meta` before
   staging or swapping, the snapshot is already a durable GC root
   (`durable_snapshots` in RFC 0004).
2. **Active journal roots:** Every journal file present in
   `~/.loom/store/v1/journal/` is an explicit `active_in_flight_ops` GC root.
   Even if a journal is in State 4 (Ambiguous) or `catalog.sqlite` is rebuilt
   from disk, `loom gc` treats every journaled `snapshot_id` and
   `root_tree_digest` as pinned and refuses to collect their objects or chunks.

### 3. Fail-Closed Preconditions

All preconditions are evaluated before writing any chunks or modifying `<dir>`.
Any violation aborts immediately with zero filesystem mutations and a `miette`
diagnostic citing the exact path and rule violated.

| Category | Precondition | Platform Check |
|---|---|---|
| Target kind | `<dir>` exists and is a real directory, not a symlink or reparse point | Unix `lstat` (`S_ISDIR`); Windows `GetFileAttributesW` (`FILE_ATTRIBUTE_DIRECTORY` and not `FILE_ATTRIBUTE_REPARSE_POINT`) |
| Non-root & writable parent | `<dir>` has a parent directory `P` distinct from `<dir>`, writable by the current user; `<dir>` is not `/`, a drive root (`C:\`), or a mount point (`dev(<dir>) == dev(P)`) | Unix `stat(P)` + `st_dev` equality; Windows `GetVolumePathNameW` + volume serial equality |
| Local filesystem | `<dir>` and `P` reside on a local filesystem with stable file identities (reject NFS, SMB/CIFS, WebDAV, SSHFS, and remote network shares) | Linux `statfs` (`f_type`); macOS `statfs` (`MNT_LOCAL`); Windows `GetDriveTypeW` (`DRIVE_FIXED` / `DRIVE_REMOVABLE`, rejecting `DRIVE_REMOTE`) |
| Disjoint from store | Canonicalized `<dir>` is neither equal to, inside, nor an ancestor of `~/.loom/store` | Canonical path prefix comparison after resolving `parent` symlinks |
| No nested mounts | Every descendant directory and file has the exact same device/volume ID as `<dir>` | Unix `st_dev`; Windows volume serial & `GetVolumePathNameW` check |
| No hardlinks | Every regular file has link count `== 1` | Unix `st_nlink == 1`; Windows `GetFileInformationByHandle` (`nNumberOfLinks == 1`) |
| Supported entry kinds only | Only regular files, directories, and valid relative symlinks (RFC 0001) are permitted; reject FIFOs, sockets, block/char devices, doors, whiteouts | Unix `S_IFMT`; Windows attributes & reparse tag inspection |
| No unsupported ACLs | Reject non-trivial POSIX/NFSv4/macOS ACLs and custom non-inherited Windows DACLs/SACLs | Linux `system.posix_acl_*` / `system.nfs4_acl`; macOS `acl_get_link_np(ACL_TYPE_EXTENDED)`; Windows security descriptor inspection |
| No xattrs (v1 strict default) | Reject files/directories carrying extended attributes (see Unresolved Questions for `--allow-lossy-metadata`) | Linux `llistxattr`; macOS `listxattr(..., XATTR_NOFOLLOW)` |
| No Windows ADS / non-symlink reparse points | Reject any NTFS/ReFS stream besides default `::$DATA`; reject junctions, volume mount points, cloud placeholder files (e.g., OneDrive), and AppExecLinks | `FindFirstStreamW` / `FindNextStreamW`; `FSCTL_GET_REPARSE_POINT` tag check (`IO_REPARSE_TAG_SYMLINK` with relative flag only) |
| Representable permissions & flags | Reject `setuid` (`0o4000`), `setgid` (`0o2000`), `sticky` (`0o1000`), immutable/append-only flags (`uchg`/`schg`, `FS_IMMUTABLE_FL`, `FS_APPEND_FL`), unreadable files, non-writable/non-searchable directories, and owner-restricted modes (e.g., `0o600`) that would silently widen under the active process `umask` | Unix `st_mode`, `st_flags` (macOS/BSD), `FS_IOC_GETFLAGS` (Linux); Windows read-only/system/hidden-conflict checks |
| RFC 0001 portable paths | Reject non-UTF-8 names, `.`, `..`, `/`, `\`, NUL, Windows reserved names, case/Unicode collisions on the target volume, absolute symlinks, and symlinks escaping `<dir>` | RFC 0001 canonical path & symlink validator |

### 4. Quiescence Detection Protocol

**Explicit invariant:** Unprivileged, portable, race-free kernel snapshots of
arbitrary live directories do not exist across Linux, macOS, and Windows.
Loom's quiescence protocol **detects** concurrent mutation across the
ingest-to-swap window and aborts cleanly before modifying `<dir>`, without
falsely claiming kernel-level snapshot isolation. Users must still target a
quiescent directory; quiescence detection is the safety net that catches
violations.

#### File and Directory Identity Tuples

Loom captures a platform-native `FileIdentity` for every traversed entry and a
`DirIdentity` for directory slots tracked in the recovery journal:

- **Unix (`FileIdentity`):** `(st_dev, st_ino, st_mode, st_nlink, st_size,
  st_mtime_sec, st_mtime_nsec, st_ctime_sec, st_ctime_nsec)`.
- **Unix (`DirIdentity`):** `(st_dev, st_ino)`.
- **Windows (`FileIdentity`):** `(volume_serial, file_id_128_or_64,
  file_attributes, n_links, file_size, last_write_time, change_time)` via
  `GetFileInformationByHandleEx` (`FileIdInfo` with fallback to
  `GetFileInformationByHandle` `nFileIndexHigh`/`Low`, plus `FileBasicInfo`).
- **Windows (`DirIdentity`):** `(volume_serial, file_id_128_or_64)`.

#### Three-Stage Detection

1. **No-follow traversal and pre-read capture:** Walk `<dir>` using
   directory-handle-relative no-follow opens (`openat(dirfd, name, O_RDONLY |
   O_NOFOLLOW | O_CLOEXEC)` on Unix; handle-relative open with
   `FILE_FLAG_OPEN_REPARSE_POINT` on Windows) so a concurrent attacker or tool
   cannot swap a regular file into a symlink between `readdir` and `open`.
   Capture `FileIdentity` via `fstat` / `GetFileInformationByHandle` on the
   opened handle before reading. Read all files through bounded streaming I/O
   (never `unsafe mmap`, eliminating `SIGBUS` UB on concurrent truncation).
2. **Post-read verification:** At EOF, verify that total bytes read exactly
   equal the pre-read `size`, re-stat the open handle to verify `FileIdentity`
   is unchanged, and re-check via `fstatat(dirfd, name, AT_SYMLINK_NOFOLLOW)`
   (or Windows path re-open) that the directory entry still refers to the same
   `(dev, ino)` / `file_id`. Any mismatch aborts immediately before committing.
3. **Full final rescan before swap:** After sibling staging, verification, and
   fsync complete—and immediately before writing `phase = "staged"` and
   executing the first rename—perform a complete no-follow rescan of `<dir>`.
   Compare the sorted tree of entry names, entry kinds, symlink targets, and
   full `FileIdentity` tuples against the snapshot captured in Stage 1.
   - If *any* entry was added, deleted, renamed, modified, re-linked, or had
     its metadata altered: abort before any rename. Delete the owned sibling
     staging directory, release any `reserved_tag` in `catalog.sqlite`, delete
     the journal, and exit with a quiescence-violation diagnostic. The
     already-committed anonymous snapshot remains durably stored in
     `~/.loom/store/v1/` (and its `snapshot_id` is printed in the diagnostic),
     while `<dir>` retains the user's concurrent edits untouched.

**Residual window:** A tiny race window inherently remains between the final
rescan finishing and the kernel executing the rename syscall. No user-space
protocol without privileged filesystem snapshots can close that window
completely; Loom therefore documents quiescence as a required precondition and
treats this protocol as defense-in-depth.

### 5. Commit-Before-Touch Protocol

Before `<dir>` is touched (and before staging begins), Loom establishes the
following strict durability sequence:

1. **Chunks durable:** Every new FastCDC chunk is written via
   `BlobStore::put_if_absent` (write temp file in `~/.loom/store/v1/tmp/`,
   verify digest, `fsync` temp file, atomic rename into
   `chunks/xx/<blake3>`, `fsync` shard directory).
2. **Catalog commit:** Within a single SQLite transaction (`WAL`,
   `synchronous=FULL`, `foreign_keys=ON`), insert canonical `ChunkMap` and
   `Tree` objects into `objects(kind, digest, bytes)` plus edge tables
   (`tree_edges`, `map_chunks`), insert the durable `snapshots` row
   (`snapshot_id`, `root_tree_digest`, pinned `map_digest` selections,
   `origin = 'sync'`, `durability = 'durable'`), and—if `--name <tag>` was
   passed—insert a tag reservation row `(tag, snapshot_id, op_uuid,
   state = 'reserved')` enforcing uniqueness across both `active` and
   `reserved` tags.
3. **Independent `.meta` export:** Write the checksummed
   `~/.loom/store/v1/snapshots/<snapshot_id>.meta` export (temp file + `fsync`
   + atomic rename + `fsync` `snapshots/` directory) as defined in RFC 0002 so
   the durable snapshot and its pinned `ChunkMap` selections can be rebuilt
   even if `catalog.sqlite` is completely lost.

Only after Step 3 returns success may Loom create the sibling staging directory
or touch anything in `parent(<dir>)`.

### 6. Same-Volume Sibling Staging

Let `P = parent(<dir>)`, `target_name = file_name(<dir>)`, and `op_uuid` be a
freshly generated UUIDv7.

1. **Create staging directory & initial journal:** Create empty sibling
   directory `stage_path = P / ".loom-stage-<op-uuid>"` using exclusive
   creation (`mkdir` without overwriting; fail closed on collision). Capture
   `parent_identity`, `source_identity`, and `stage_identity`, and write the
   initial recovery journal (`phase = "staging"`) before materializing any
   files. Writing the journal at this point ensures that even a crash or
   `ENOSPC` mid-staging leaves a tracked, self-cleaning staging directory and
   prevents orphaned tag reservations.
2. **Materialize verified tree:** Materialize `root_tree_digest` into
   `stage_path` using RFC 0002's materialization engine:
   - Single-chunk regular files call `BlobStore::try_clone_into`; if
     `CloneOutcome::Unsupported`, fall back to a verified streaming copy. Set
     the portable `executable` mode bit on the independent target file.
   - Multi-chunk regular files stream-assemble chunks directly into the target
     file while verifying each `chunk_digest` and the whole-file `file_digest`.
   - Empty files create 0-byte regular files (`file_digest = BLAKE3(b"")`).
   - Symlinks create validated relative symlinks.
   - Record exact per-file counters (`cloned`, `copied`, `stream_assembled`,
     bytes, counts) for telemetry.
3. **Verify and sync staged tree:** Confirm that every staged file's size,
   content digest (verified during streaming assembly and verified by reading
   back cloned single-chunk files in v1 so silent store corruption cannot be
   swapped over `<dir>`), mode bit, and directory structure reconstruct
   `root_tree_digest` exactly. No receipt or hidden marker files are written
   inside `stage_path` (preserving RFC 0002's clean-workspace invariant).
   `fsync` every staged regular file, `fsync` every staged subdirectory
   bottom-up, `fsync` `stage_path`, and `fsync` `P`.

### 7. Durable Recovery Journal Specification

Journals live at `~/.loom/store/v1/journal/<op-uuid>.json` and are always
written atomically via temp file in `journal/` + `fsync` + rename + `fsync`
`journal/`.

To detect torn or corrupted journal files without relying on JSON
canonicalization rules, each journal uses a human-inspectable two-part text
framing: line 1 is `blake3:<64-lowercase-hex>\n`, and the remaining bytes are
pretty-printed UTF-8 JSON whose exact raw byte sequence is hashed by line 1:

```text
blake3:4e91c7d82a6f0b3e5c1a9d8f7e6b5a4c3d2e1f0a9b8c7d6e5f4a3b2c1d0e9f8a
{
  "schema_version": 1,
  "op_uuid": "0194b8c2-7e10-7a3b-9c4d-2e5f6a7b8c9d",
  "created_at_unix_ms": 1797978613859,
  "phase": "staged",
  "swap_strategy": "two_rename_posix",
  "parent_path": "/Users/dev/project",
  "target_path": "/Users/dev/project/artifacts",
  "target_name": "artifacts",
  "stage_name": ".loom-stage-0194b8c2-7e10-7a3b-9c4d-2e5f6a7b8c9d",
  "backup_name": ".loom-backup-0194b8c2-7e10-7a3b-9c4d-2e5f6a7b8c9d",
  "parent_identity": { "unix": { "dev": 16777234, "ino": 8192041 } },
  "source_identity": { "unix": { "dev": 16777234, "ino": 8192108 } },
  "stage_identity":  { "unix": { "dev": 16777234, "ino": 8240519 } },
  "snapshot_id": "snap_01J9K7P2M4Q8R1S3T5V7W9X0Y2",
  "root_tree_digest": "9a4f1c8e2d70b1a4c3e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b",
  "reserved_tag": "v1",
  "source_summary": {
    "file_count": 334,
    "logical_bytes": 50541363
  }
}
```

#### Journal Fields

- **`schema_version`:** Must be `1`; unknown versions fail closed into State 4.
- **`op_uuid`:** UUIDv7 matching the journal filename `<op-uuid>.json`.
- **`phase`:** Progress hint (`"staging"`, `"staged"`, `"orig_moved_to_backup"`,
  `"swapped"`, `"finalized"`, `"cleaning_backup"`). **Recovery never trusts
  `phase` over live filesystem identities**; `phase` only distinguishes
  pre-finalization vs. authorized backup cleanup once identities are already
  verified.
- **`swap_strategy`:** One of `"atomic_exchange"`, `"two_rename_posix"`, or
  `"two_rename_windows"`. Under `"atomic_exchange"`, `backup_name` equals
  `stage_name` because the atomic exchange swaps the two directory entries in
  place.
- **`parent_identity`, `source_identity`, `stage_identity`:** Platform-tagged
  `DirIdentity` structs (`{ "unix": { "dev", "ino" } }` or `{ "windows": {
  "volume_serial", "file_id" } }`).
- **`snapshot_id`, `root_tree_digest`, `reserved_tag`:** Pinned GC roots and
  finalization metadata.

### 8. Journaled Swap Protocol

Immediately after Stage 3 of quiescence detection (final rescan of `<dir>`)
succeeds, Loom updates the journal to `phase = "staged"` (atomic write + fsync
+ fsync `journal/`) and executes one of three platform swap strategies:

#### Path A: Atomic Directory Exchange (Linux & macOS where supported)

- **Linux:** `renameat2(parent_fd, target_name, parent_fd, stage_name,
  RENAME_EXCHANGE)`. If the kernel or filesystem returns `ENOSYS`, `EINVAL`, or
  `EOPNOTSUPP`, record `swap_strategy = "two_rename_posix"` in the journal and
  fall back cleanly to Path B.
- **macOS:** `renameatx_np(parent_fd, target_name, parent_fd, stage_name,
  RENAME_SWAP)` (supported on APFS and HFS+). Fall back to Path B if
  unsupported.
- **Result:** In a single atomic kernel transition with **zero visibility gap**,
  `target_name` now points to `stage_identity` and `stage_name` (serving as
  `backup_name`) now points to `source_identity`.
- Immediately call `fsync(parent_fd)` and persist `phase = "swapped"`.

#### Path B: Journaled Two-Rename (POSIX fallback)

1. Verify `backup_name` does not exist in `parent_fd`. Rename `target_name ->
   backup_name` using `renameat2(..., RENAME_NOREPLACE)` on Linux or
   `renameatx_np(..., RENAME_EXCL)` on macOS when available, otherwise
   `renameat` after verifying absence under exclusive lock.
2. Call `fsync(parent_fd)` and persist `phase = "orig_moved_to_backup"`.
3. Rename `stage_name -> target_name` via `renameat`.
   - If Step 3 fails for any reason, immediately attempt rollback
     `backup_name -> target_name`, call `fsync(parent_fd)`, confirm
     `identity(target_name) == source_identity`, clean up `stage_name`, release
     `reserved_tag`, remove the journal, and return the error. If rollback
     itself fails, leave the journal intact and direct the user to `loom
     recover`.
4. Call `fsync(parent_fd)` and persist `phase = "swapped"`.

**Visibility gap acknowledgment:** Between Step 1 and Step 3, `<dir>` briefly
does not exist at `target_path`. Any concurrent process observing `<dir>`
(already outside the quiescence precondition) can see `ENOENT` during that
window.

#### Path C: Windows Same-Volume Write-Through Two-Rename

Windows lacks a portable unprivileged atomic directory exchange API across NTFS
and ReFS. Loom therefore uses `MoveFileExW` with `MOVEFILE_WRITE_THROUGH` only—
explicitly **omitting** `MOVEFILE_REPLACE_EXISTING` (never overwrite an
existing entry) and **omitting** `MOVEFILE_COPY_ALLOWED` (never fall back to a
non-atomic cross-volume copy):

1. Verify `backup_path` does not exist. Call
   `MoveFileExW(target_path, backup_path, MOVEFILE_WRITE_THROUGH)`.
   - On `ERROR_SHARING_VIOLATION` (32) or `ERROR_ACCESS_DENIED` (5): `<dir>`
     was never moved. Clean up owned `stage_path`, release `reserved_tag`,
     delete the journal, and emit an actionable `miette` diagnostic stating
     that an open handle prevented moving `<dir>` (noting common causes: open
     shell inside `<dir>`, editor/IDE, Explorer window, or antivirus scanner)
     and confirming `<dir>` was left untouched.
2. Persist `phase = "orig_moved_to_backup"` in the journal (and attempt parent
   directory handle flush where permitted).
3. Call `MoveFileExW(stage_path, target_path, MOVEFILE_WRITE_THROUGH)` (with a
   short bounded retry loop for transient antivirus locks on newly staged
   files).
   - If Step 3 still fails (e.g., persistent `ERROR_SHARING_VIOLATION` /
     `ERROR_ACCESS_DENIED`): immediately restore
     `MoveFileExW(backup_path, target_path, MOVEFILE_WRITE_THROUGH)` with
     bounded retry. If restore succeeds, verify `identity(target_path) ==
     source_identity`, delete `stage_path`, release `reserved_tag`, delete the
     journal, and report the sharing violation cleanly. If restore is also
     blocked, preserve the journal untouched and instruct the user to close
     open handles and run `loom recover`.
4. Persist `phase = "swapped"` in the journal.

#### Post-Swap Finalization and Owned Backup Cleanup (All Paths)

1. In `catalog.sqlite` (`synchronous=FULL`), mark the sync operation finalized
   and promote any `reserved_tag` from `'reserved'` to `'active'`.
2. Persist `phase = "finalized"` in the journal.
3. Inspect the backup slot (`backup_name`, or `stage_name` under
   `atomic_exchange`): verify it matches `source_identity`, resides on
   `parent_identity`'s volume, and its contents/metadata are unchanged relative
   to the pre-swap rescan.
4. Persist `phase = "cleaning_backup"` in the journal. This transition records
   that finalization succeeded and recursive deletion of the owned backup
   directory is now authorized (so if deletion is interrupted mid-tree,
   recovery knows why the backup is partial and may safely resume deleting it).
5. Recursively delete the backup directory using no-follow directory traversal,
   then `fsync(parent_fd)` (POSIX).
   - If deletion fails due to a transient lock (e.g., Windows antivirus holding
     a file inside `.loom-backup-<op-uuid>`), keep the journal at
     `phase = "cleaning_backup"`, report `cleanup: pending (<backup_path>)` in
     telemetry, and let the next `loom recover` or startup check finish
     cleanup once the lock clears.
6. Delete `~/.loom/store/v1/journal/<op-uuid>.json` and `fsync` `journal/`.

### 9. Process-Crash vs. Power-Loss Durability Boundaries

RFC 0003 distinguishes two durability domains explicitly
(`ax:portability-and-reality-first`):

- **Process-crash recovery (guaranteed on all platforms):** Survives `SIGKILL`,
  `SIGABRT`, Rust panics, and OOM kills after any syscall or SQLite
  transaction. Because the OS kernel maintains coherent page-cache and
  directory-entry state across process termination, every interrupted point is
  deterministically resolved by the Section 10 state machine.
- **Power-loss and kernel-panic recovery (platform- and hardware-bounded):**
  - **Linux (`ext4`, `btrfs`, `xfs`):** `fsync` on files, directories, parent
    directories, and SQLite (`synchronous=FULL`) enforces write ordering to
    durable storage whenever the filesystem mount and storage controller honor
    write barriers / FUA.
  - **macOS (`APFS`):** POSIX `fsync(2)` flushes to the drive's volatile write
    cache rather than guaranteeing physical media persistence; true media flush
    requires `fcntl(fd, F_FULLFSYNC)` (and SQLite `PRAGMA fullfsync = ON`).
    Loom uses `F_FULLFSYNC` at critical durability barriers (`.meta` exports,
    journal writes, SQLite commits, and the pre-swap parent directory barrier),
    while the exact per-staged-file `F_FULLFSYNC` vs. barrier-only policy is
    tracked in Unresolved Questions.
  - **Windows (`NTFS`, `ReFS`):** `FlushFileBuffers` flushes file contents and
    `MOVEFILE_WRITE_THROUGH` requests write-through metadata renames. NTFS and
    ReFS metadata journals keep the volume structurally consistent after power
    loss, but unprivileged directory-handle flushing can be restricted or
    ignored by drivers; write-ordering guarantees across directory renames and
    journal files under sudden power loss are therefore weaker than POSIX
    `fsync(dir_fd)`.
  - Across all operating systems, no unprivileged user-space binary can defeat
    storage hardware that lies about cache flushes or mounts configured with
    barriers disabled.

### 10. Identity-Based Crash Recovery State Machine

Recovery begins by reading `~/.loom/store/v1/journal/<op-uuid>.json` and
verifying:
1. Line 1's `blake3:<hex>` matches the BLAKE3 digest of the JSON body.
2. `schema_version == 1` and `op_uuid` matches the filename.
3. `parent_path` exists and its live `DirIdentity` equals
   `journal.parent_identity`.

If any of checks 1–3 fails, recovery enters **State 4 (Ambiguous)** immediately.

Otherwise, Loom probes the live directory entries in `parent_path` using
no-follow lookups:
- `T`: live identity at `target_name` (`Absent` | `Source` | `Stage` | `Other`)
- `B`: live identity at `backup_name` (`Absent` | `Source` | `Stage` | `Other`)
- `S`: live identity at `stage_name` (`Absent` | `Source` | `Stage` | `Other`)

*(Under `swap_strategy == "atomic_exchange"`, `backup_name == stage_name`, so
`B` and `S` refer to the single sibling slot `X`: pre-swap is `T=Source,
X=Stage`; post-swap is `T=Stage, X=Source`.)*

```text
                        [Read & verify journal + parent_identity]
                                           |
             +-----------------------------+-----------------------------+
             |                             |                             |
             v                             v                             v
    T == Source                   T == Absent                   T == Stage
    (Pre-swap)                    B == Source                   (Swap happened)
             |                             |                             |
    +--------+--------+           +--------+--------+           +--------+--------+
    | B Absent (or    |           | S in            |           | phase !=        |
    | X==Stage) & S   |           | {Stage, Absent} |           | cleaning_backup |
    | in {Stage,Abs.} |           +--------+--------+           +--------+--------+
    +--------+--------+                    |                             |
             v                             v                    Verify T matches
      [STATE 1: ABORT]            [STATE 2: RESTORE]            root_tree_digest
      - Release tag               - Rename B -> T               Finalize DB + tag
      - Delete owned S            - fsync(parent)               Verify B unchanged
      - Clear journal             - Release tag                 (if B present)
                                  - Delete owned S              Set cleaning_backup
                                  - Clear journal                        |
                                                                         v
                                                                [STATE 3: FINISH]
                                                                - If B == Source:
                                                                    delete owned B
                                                                    fsync(parent)
                                                                - Clear journal

             * Any other combination, identity mismatch, digest mismatch,
               or corrupt journal -> [STATE 4: AMBIGUOUS — PRESERVE ALL] *
```

#### Exact Classification Table

| State | Live Filesystem Condition | Recovery Action |
|---|---|---|
| **State 1: Original Intact** | `T == Source`, and either (`two_rename_*`: `B == Absent`, `S ∈ {Stage, Absent}`) or (`atomic_exchange`: `X ∈ {Stage, Absent}`) | Abort sync. Release `reserved_tag` for `op_uuid` (keep committed durable snapshot). If `S == Stage` (or `X == Stage`), recursively delete owned stage dir (no-follow) and `fsync(parent)`. Delete journal. |
| **State 2: Original Missing, Backup Intact** | `T == Absent`, `B == Source`, `S ∈ {Stage, Absent}` (`two_rename_*` only) | Restore `B -> T`, `fsync(parent)`, verify `identity(T) == Source`. Release `reserved_tag`. If `S == Stage`, recursively delete owned `S` and `fsync(parent)`. Delete journal. |
| **State 3a: Stage Installed (Pre-Cleanup)** | `T == Stage`, `phase ∈ {"staging", "staged", "orig_moved_to_backup", "swapped", "finalized"}`, and either (`two_rename_*`: `B ∈ {Source, Absent}`, `S == Absent`) or (`atomic_exchange`: `X ∈ {Source, Absent}`) | Verify live contents of `T` match `journal.root_tree_digest` (if mismatch -> **State 4**). Finalize snapshot & activate `reserved_tag` in `catalog.sqlite`. If backup slot (`B` or `X`) `== Source`, verify it is unchanged relative to pre-swap snapshot (if modified -> **State 4**), persist `phase = "cleaning_backup"`, delete owned backup, `fsync(parent)`. Delete journal. |
| **State 3b: Stage Installed (Resuming Cleanup)** | `T == Stage`, `phase == "cleaning_backup"`, and either (`two_rename_*`: `B ∈ {Source, Absent}`, `S == Absent`) or (`atomic_exchange`: `X ∈ {Source, Absent}`) | Finalization and backup deletion were already authorized. Do *not* require `T` to still match `root_tree_digest` (the user may have edited their active directory since swap) and do *not* require backup to be complete (an earlier kill may have deleted part of it). Confirm backup slot (`B` or `X`) still has `source_identity` if present (if `Other` -> **State 4**), resume deleting owned backup, `fsync(parent)`, and delete journal. |
| **State 4: Ambiguous** | Any other combination—including corrupt journal, missing/changed `parent_identity`, `Other` identity in `T`/`B`/`S`, both `T` and `B` missing, pre-cleanup digest mismatch on `T`, or unexpected modification of `B` | **Preserve everything untouched.** Do not rename or delete any directory, do not delete the journal, keep `snapshot_id`/`root_tree_digest` pinned as GC roots. Emit a `miette` report listing the journal path, `op_uuid`, exact paths and observed vs. expected identities for `parent`/`target`/`backup`/`stage`, the safe `snapshot_id` recoverable via `loom checkout`, and next steps. |

**Interrupted cleanup invariant:** Recursive deletion during recovery *only*
operates on a directory whose top-level `DirIdentity` matches the recorded
`stage_identity` (States 1–2) or `source_identity` (State 3) on
`parent_identity`'s volume, and always uses handle-relative no-follow traversal
so a symlink inside the directory can never redirect deletion outside it.

### 11. Honest Telemetry Contract

Upon completion, `loom sync` emits observed operational metrics only:

- **Identity:** `snapshot_id`, optional `tag`, `root_tree_digest`.
- **Store ingest bytes:** `logical_bytes` (sum of regular file sizes in
  `<dir>`), `new_chunk_bytes` + `new_chunk_count`, and `reused_chunk_bytes` +
  `reused_chunk_count` (deduplicated against `~/.loom/store/v1/chunks/`).
- **Materialization breakdown:**
  - `cloned_files` / `cloned_bytes` (`BlobStore::try_clone_into` returned
    `Cloned`)
  - `copied_files` / `copied_bytes` (single-chunk fallback copy)
  - `stream_assembled_files` / `stream_assembled_bytes` (multi-chunk direct
    streaming assembly)
  - `empty_files`, `symlinks`, `directories` (shown in verbose mode)
- **Operational status:** `elapsed` wall-clock duration and `cleanup` status
  (`complete` or `pending (<backup_path>)`).

**Prohibited inference:** Loom MUST NOT compute or display "disk space saved"
from `reused_chunk_bytes` or `cloned_bytes`. Physical disk savings depend on
filesystem block size, tail-packing, CoW extent sharing, multi-chunk assembly,
and whether other clones still pin blocks—none of which can be inferred from
logical chunk counts.

### 12. Failure-Injection Verification Matrix

Before RFC 0003 advances to Stage 3 (Available), the implementation MUST pass
an automated failure-injection suite covering every row below:

| Failure Class | Injection Point | Required Observable Outcome |
|---|---|---|
| **Process kill (`SIGKILL`) — Pre-commit** | Mid chunk write; after DB commit before `.meta` export | `<dir>` untouched; no active journal; unreferenced chunks reclaimable by `loom gc` |
| **Process kill — During staging** | Mid file materialization inside `.loom-stage-<op-uuid>` (`phase = "staging"`) | State 1 recovery deletes owned `.loom-stage-*`, releases `reserved_tag`, clears journal; `<dir>` untouched |
| **Process kill — Pre-swap** | After `phase = "staged"`, before first rename | State 1 recovery aborts cleanly, deletes stage, releases tag; `<dir>` untouched |
| **Process kill — Stale phase after `orig -> backup`** | Immediately after `orig -> backup` rename, *before* updating journal from `"staged"` to `"orig_moved_to_backup"` | Proves recovery ignores stale `phase`: State 2 restores `backup -> orig`, deletes stage, releases tag, clears journal |
| **Process kill — Mid two-rename** | After `phase = "orig_moved_to_backup"`, before `stage -> orig` | State 2 restores `backup -> orig`, cleans stage, releases tag, clears journal |
| **Process kill — Stale phase after swap** | Immediately after `stage -> orig` (or `RENAME_EXCHANGE` / `RENAME_SWAP`), *before* updating journal to `"swapped"` | State 3a verifies `root_tree_digest` on `<dir>`, finalizes DB & tag, verifies & deletes backup, clears journal |
| **Process kill — Pre-cleanup** | After `phase = "finalized"`, before deleting backup | State 3a verifies backup unchanged, transitions to `cleaning_backup`, deletes backup, clears journal |
| **Process kill — Mid backup deletion** | After deleting half of backup entries (`phase = "cleaning_backup"`), plus user edits a file inside active `<dir>` | State 3b resumes deleting owned backup without falsely flagging active `<dir>` edits as ambiguous; clears journal |
| **Process kill — Post-cleanup** | After backup deleted, before journal unlinked | State 3b sees `B == Absent`, clears journal cleanly |
| **Disk full (`ENOSPC`)** | During chunk write; during `.meta` export; during sibling staging; during journal write | `<dir>` untouched; temp/staging files cleaned; `miette` identifies whether store volume or target volume ran out of space |
| **Windows sharing violation** | Open file handle inside `<dir>` during `orig -> backup`; handle inside `stage` during `stage -> orig`; handle inside `backup` during cleanup | Pre-swap lock aborts leaving `<dir>` untouched; mid-swap lock rolls back `backup -> orig`; cleanup lock finalizes sync with `cleanup: pending` and completes on `loom recover` |
| **Concurrent mutation** | Modify file mid-read; add/delete/modify file during staging | Caught by post-read check or final rescan; `<dir>` untouched with user's edits preserved; stage cleaned; tag released |
| **Concurrent `loom gc`** | Live `loom gc` alongside `loom sync`; `loom gc` immediately after crash at every boundary (including State 4 Ambiguous) | Live `gc` serialized by exclusive store lock; post-crash `gc` runs recovery first and never collects any chunk referenced by a durable snapshot or active journal |
| **Ambiguous external interference** | After crash in State 2, user creates a new directory at `<dir>`; or replaces `backup` with another directory; or truncates journal file | State 4 triggers; zero files renamed or deleted; journal and GC roots preserved; exact paths and identities reported |
| **Catalog wipe after commit** | Delete `catalog.sqlite` after commit-before-touch | Catalog rebuilds snapshot from `snapshots/<id>.meta` + chunks (RFC 0002); `loom checkout <snapshot_id>` reproduces `<dir>` bit-for-bit |

## Drawbacks

1. **Peak disk space amplification during staging:** Keeping `<dir>` intact
   while staging `.loom-stage-<op-uuid>` alongside it on the same volume means
   syncing a large directory of multi-chunk files (or syncing on non-CoW
   filesystems like ext4/NTFS) temporarily requires up to ~2× `<dir>`'s size on
   the target volume—and up to ~3× if `~/.loom/store` shares that volume and
   all chunks are brand new.
2. **Latency of full verification and fsync barriers:** Streaming ingest, full
   staging, post-stage digest verification, directory/file fsync barriers, and
   the final quiescence rescan make `loom sync` significantly slower than an
   unsafe in-place rewrite or hardlink pass.
3. **Friction from strict fail-closed preconditions:** Real developer
   directories routinely contain macOS `com.apple.quarantine` /
   `com.apple.FinderInfo` xattrs, hardlinked package caches (e.g., `pnpm` or
   Git object links), or restrictive file modes. Failing closed protects users
   from silent data loss, at the cost of rejecting directories that initially
   look ordinary.
4. **Brief visibility gap on non-exchange platforms:** Windows and POSIX
   filesystems lacking `RENAME_EXCHANGE` / `RENAME_SWAP` briefly expose
   `ENOENT` at `<dir>` between the two renames.
5. **Requires a writable parent directory:** Users cannot `loom sync` a volume
   mount point, drive root, or directory whose parent is read-only because
   sibling staging requires creating entries in `parent(<dir>)`.

## Rationale and Alternatives

### Alternative 1: In-Place Per-File Replacement Inside `<dir>`

**Steelman:** Replacing files one by one inside `<dir>` (via per-file temp file
+ rename) reduces peak extra disk space from O(entire directory) to O(largest
single file), works when `parent(<dir>)` is read-only or `<dir>` is a mount
point, and avoids any directory-level visibility gap.

**Why rejected:** A crash or Windows sharing violation on file #437 leaves
`<dir>` in a mixed half-old/half-new state with no atomic rollback. Structural
transitions (replacing a file with a directory or symlink) cannot be executed
atomically in place, and crash recovery would need a complex per-file undo log
instead of a single directory-level identity state machine.

### Alternative 2: Stage Inside `~/.loom/store/v1/tmp/`

**Steelman:** Keeping staging directories inside `~/.loom/store/v1/tmp/` avoids
ever creating temporary `.loom-stage-*` or `.loom-backup-*` entries inside a
user's parent directory.

**Why rejected:** Whenever `<dir>` lives on a different partition, external
drive, or Windows Dev Drive than `~/.loom/store`, renaming out of `store/v1/tmp`
fails with `EXDEV`. Falling back to a cross-volume copy directly over `<dir>`
would forfeit atomic swap and crash recoverability.

### Alternative 3: Hardlink Single-Chunk Store Files Into `<dir>`

**Steelman:** Hardlinking single-chunk blobs into `<dir>` delivers instant,
zero-extra-space deduplication even on `ext4` and `NTFS` where CoW reflinks
are unavailable.

**Why rejected:** Violates `ax:independence-over-aliasing`. Any same-user
`chmod +w` or tool mutation silently corrupts the authoritative store object
and every other checkout sharing that inode, and reintroduces the need for a
`loom detach` escape hatch.

### Alternative 4: OS Filesystem Snapshots for Live Directories

**Steelman:** Using APFS local snapshots, Btrfs/ZFS snapshots, or Windows
Volume Shadow Copy Service (VSS) would allow ingesting a point-in-time view of
a live, actively mutating directory without quiescence aborts.

**Why rejected:** Violates `ax:portability-and-reality-first`. VSS and many
snapshot APIs require administrator/root privileges or specific filesystems
(absent on standard `ext4` and unprivileged Windows setups), and even with a
snapshot at ingest time, swapping back in place would still silently discard
writes made to `<dir>` after the snapshot was taken.

### Alternative 5: Trust SQLite Journal Phase Alone

**Steelman:** Reading `journal.phase` directly from `catalog.sqlite` and
replaying the next step simplifies recovery code and avoids platform-specific
`DirIdentity` plumbing.

**Why rejected:** OS directory renames and SQLite commits cannot be combined
into one ACID transaction. Any crash between a rename syscall and the journal
update leaves `phase` stale; blindly acting on a stale phase could delete a
restored original or overwrite user-created directories.

### Alternative 6: Do Nothing (Ship Only `loom ingest` + `loom checkout`)

**Steelman:** Removing `loom sync` from the MAP eliminates the single most
dangerous command in the tool and keeps every operation strictly non-destructive.

**Why rejected:** Users who want to deduplicate and verify an existing local
directory in place will otherwise script `loom ingest`, `loom checkout`, `mv`,
and `rm -rf` by hand—getting none of the quiescence checks, identity-verified
crash recovery, or Windows lock rollback that Loom can engineer once and test
under fault injection.

## Prior Art

- **SQLite Atomic Commit & WAL Recovery:** Informative both for separating
  durable commit barriers from in-place state transitions and for explicitly
  distinguishing process-crash safety from `F_FULLFSYNC` / storage-controller
  power-loss boundaries.
- **Linux `renameat2(RENAME_EXCHANGE)` and macOS `renamex_np(RENAME_SWAP)`:**
  First-class same-volume atomic directory exchange primitives that eliminate
  the two-rename visibility gap where supported while degrading cleanly to
  journaled two-rename elsewhere.
- **Atomic deployment systems (`ostree`, Nix profiles, `rsync --delay-updates`):**
  Demonstrate the value of same-volume staging and verify-before-flip; Loom
  differs because its outputs must be ordinary real directories rather than
  symlinks so compilers, IDEs, and Windows tools see native directories.
- **Backup scanners (`restic`, `borg`, `kopia`):** Use `(dev, ino, size, mtime,
  ctime)` identity checks to detect concurrent file modification during scans
  honestly without claiming kernel-level snapshot isolation.
- **Cargo & `rustup` Windows extraction/update paths:** Document the real-world
  frequency of `ERROR_SHARING_VIOLATION` / `ERROR_ACCESS_DENIED` caused by
  Windows Defender and open handles, motivating bounded retry, safe rollback,
  and deferred backup cleanup.

## Unresolved Questions

### Before Stage 2 (Load-Bearing Owner Decisions)

- **Strict xattr rejection vs. `--allow-lossy-metadata` opt-in:** On macOS,
  downloaded and Finder-inspected directories routinely carry
  `com.apple.quarantine`, `com.apple.FinderInfo`, or `com.apple.provenance`.
  Should v1 `loom sync` reject *all* xattrs unconditionally, or accept an
  explicit `--allow-lossy-metadata` flag (or an opt-in allowlist of known-benign
  xattrs) that logs every dropped attribute before proceeding?
- **Pre-staging free-space guardrails:** Syncing a large multi-chunk directory
  on a non-CoW volume can temporarily double volume usage. Should `loom sync`
  query available volume space (`statvfs` / `GetDiskFreeSpaceExW`) before
  staging and fail fast when free space is below a safety margin (e.g.,
  `estimated_stage_bytes + 5%`), or rely purely on `ENOSPC` detection and
  rollback?
- **macOS `F_FULLFSYNC` and Windows power-loss boundary:** Calling
  `F_FULLFSYNC` on every staged file in a 10,000-file tree on APFS is
  prohibitively slow, whereas calling `F_FULLFSYNC` only at the durability
  barriers (`.meta` export, journal writes, SQLite commits, and pre-swap parent
  barrier) is fast and orders barriers cleanly. Confirm the exact barrier-only
  vs. per-file policy and the exact power-loss guarantee documented per
  filesystem (`APFS`, `ext4`, `Btrfs`, `NTFS`, `ReFS`).
- **Tag reservation semantics under State 4 (Ambiguous):** When a sync aborts
  cleanly (State 1 or 2), releasing `reserved_tag` lets the user retry
  `--name v1` immediately. When recovery hits State 4 (Ambiguous), should
  `reserved_tag` remain locked until the ambiguous journal is explicitly
  resolved so a second `loom sync --name v1` cannot silently hijack the tag?
- **Manual resolution UX for State 4 (Ambiguous):** Once a user inspects an
  ambiguous state and manually resolves `<dir>` and any sibling directories,
  what exact command clears the journal and releases its GC pin (e.g.,
  `loom recover --ack-manual <op-uuid>` with a confirmation prompt or
  `--force`)? Also confirm whether automatic startup recovery for States 1–3
  should always print a concise notice to `stderr` or stay quiet unless
  `--verbose`.

### During Stage 2 (Implementation Details)

- **Windows transient-lock retry parameters:** Exact retry count and backoff
  schedule for `ERROR_SHARING_VIOLATION` / `ERROR_ACCESS_DENIED` on
  `stage -> target` rename, rollback restore, and post-swap backup deletion.
- **Windows file identity precision:** Using 128-bit `FILE_ID_128` via
  `GetFileInformationByHandleEx(FileIdInfo)` on NTFS/ReFS with fallback to
  64-bit `nFileIndexHigh`/`Low`, and whether `birthtime`/`creation_time` should
  be included in `DirIdentity` to further reduce theoretical inode-reuse risk.
- **Cloned-file verification fast path:** Whether single-chunk files cloned via
  `BlobStore::try_clone_into` always re-hash the staged clone before swap or
  may rely on `BlobStore`'s write-time verification plus metadata verification
  when `try_clone_into` succeeds.

### In Stage 3 (Real-Use Observation)

- **Quiescence false-positive rate in daily developer use:** How often
  background OS services (macOS Spotlight/`.DS_Store`, Windows Search/Defender)
  trigger quiescence aborts on real project directories, and whether a future
  ignore/exclude filter is needed.

## Future Possibilities

- **`loom sync --dry-run`:** Run all precondition checks and estimate chunk
  deduplication and materialization breakdown without writing chunks or
  touching `<dir>`.
- **`loom diff <dir> <ref>` / `--verify-only`:** Verify a live directory
  against a committed snapshot without staging or swapping.
- **Optional richer metadata profiles:** Future extensions to RFC 0001 could
  opt into preserving POSIX `uid`/`gid`, full mode bits, xattrs, or ACLs under
  a non-portable profile without changing v1 portable `Tree` identity.
- **Multi-chunk CoW acceleration (RFC 0002 Phase 5):** If real workloads
  justify an optional bounded whole-file CoW accelerator, repeated `loom sync`
  runs on large unchanged multi-chunk files could clone directly instead of
  stream-assembling, reducing both sync latency and peak staging disk usage.
- **Machine-readable telemetry (`--json`):** Structured JSON output for `loom
  sync` telemetry and `loom recover --dry-run` in automated CI environments.


