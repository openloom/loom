---
stage: available
axioms:
  - ax:logical-identity-over-physical-layout
  - ax:independence-over-aliasing
  - ax:explicit-durability-boundaries
  - ax:portability-and-reality-first
requires:
  - 0001 >= accepted
  - 0002 >= accepted
---

# RFC 0003: In-Place Directory Sync and Crash Recovery

## Summary

This RFC specifies the CLI contract, fail-closed preconditions and tentative
three-class host metadata boundary, quiescence detection protocol,
commit-before-touch durability boundary, pre-flight free-space check and
same-volume sibling staging, journaled swap protocol, identity-based crash
recovery state machine (`loom recover` and automatic startup checks), honest
telemetry, and failure-injection verification matrix for `loom sync <dir>
[--name <tag>] [--allow-lossy-metadata]` across Linux, macOS, and Windows.
Building on the canonical Merkle identity of RFC 0001, the local chunk store
and catalog of RFC 0002, and the three-tier durability model of RFC 0004,
`loom sync` offers one hard guarantee: **a verified, crash-recoverable round
trip of `<dir>` through `~/.loom/store/v1/` into ordinary, mutable, independent
files**. Saved disk space via copy-on-write (CoW) cloning or deduplication is
an observed outcome, never an unconditional promise.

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
4. **Silent metadata loss:** Because Loom's canonical `Tree` identity
   intentionally records only portable paths, executable bits, and content
   digests (`ax:logical-identity-over-physical-layout`), naively replacing
   `<dir>` can silently swallow hardlinks (`nlink > 1`), nested mounts, FIFOs
   or sockets, reparse points, security-policy metadata (ACLs, macOS
   quarantine, Windows `Zone.Identifier`, Linux capabilities/SELinux labels),
   or application/desktop-shell xattrs and Alternate Data Streams (ADS)—turning
   an ordinary-looking sync into silent data or trust-boundary corruption.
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

- **Guaranteed:** Every `loom sync <dir>` commits a crash-recoverable, verified
  snapshot plus checksummed `.meta` export in `~/.loom/store/v1/` *before*
  `<dir>` is touched, replaces `<dir>` with an ordinary, mutable, independent
  file tree verified against the committed `root_tree_digest`, and recovers
  cleanly from any process crash at any syscall or database boundary. Under
  Loom's three-tier durability model (`ax:explicit-durability-boundaries`),
  passing `--name <tag>` creates a **Tier 1 named pin** (never auto-evicted
  until `loom unpin`), whereas an unnamed `loom sync <dir>` transitions to a
  **Tier 3 budget-evictable snapshot** once the swap finalizes cleanly (while
  printing a one-line hint showing how to `loom pin` it permanently).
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
   parent and that Loom's own CWD is not inside `./artifacts`. Walking
   `./artifacts` without following symlinks, Loom rejects nested mounts,
   hardlinked regular files (`nlink > 1`), special files, non-symlink reparse
   points, and unrepresentable permissions. Applying the tentative three-class
   host metadata boundary grounded in
   `ax:logical-identity-over-physical-layout`, Loom automatically ignores
   Class 1 kernel-synthesized ambient bookkeeping (`mtime`, `uid`/`gid`, inode
   numbers, macOS `com.apple.provenance` / `com.apple.macl`, ambient default
   Linux `security.selinux` labels) while failing closed on Class 2
   security-policy metadata (e.g., `com.apple.quarantine`, `Zone.Identifier`,
   `security.capability`, custom SELinux contexts, ACLs, owner-restricted modes
   like `0o600` that widen under `umask`) and Class 3 application/desktop-shell
   metadata (e.g., `user.*`, `com.apple.ResourceFork`, `com.apple.FinderInfo`)
   unless the user explicitly opts in via `--allow-lossy-metadata`. For each
   regular file, Loom captures its pre-read OS identity and stat metadata,
   streams its bytes through FastCDC v2020 and BLAKE3 (never `mmap`), and
   re-checks its identity immediately after EOF to catch mid-read writes.

2. **Commit before touch (strict write order):**
   Loom executes a four-step durability sequence matching RFC 0002's
   crash-consistency invariant: (1) writes and verifies all new chunks
   atomically into `~/.loom/store/v1/chunks/`; (2) writes and durably syncs the
   independent checksummed export `~/.loom/store/v1/snapshots/snap_01J....meta`
   (including the canonical `Tree`/`ChunkMap` closure, `snapshot_maps`, and the
   reserved pin `{name: "v1", state: "reserved", op_uuid}`); (3) writes and
   durably syncs the initial recovery journal
   `~/.loom/store/v1/journal/<op-uuid>.loom-journal` (`phase = "preparing"`);
   and (4) commits `catalog.sqlite` **last** (`WAL`, `synchronous=FULL`, plus
   `PRAGMA fullfsync = ON` on macOS), inserting the `snapshots` row
   (`origin = 'local_sync'`) and `pins(state = 'reserved', op_uuid)`. Because
   `.meta` and `.loom-journal` are durable *before* `catalog.sqlite` commits, a
   kill at any step can never leak an orphaned `reserved` pin without a
   journal, and `./artifacts` has not been modified by a single byte.

3. **Pre-flight space check, same-volume sibling staging, and verification:**
   Before allocating any staged files, Loom queries free space on
   `./artifacts`'s parent volume (`statvfs` / `GetDiskFreeSpaceExW`) and fails
   closed with a `miette` diagnostic if available space is below
   `estimated_stage_bytes + 5%`. Once the space check passes, Loom creates an
   empty sibling directory `./.loom-stage-<op-uuid>` in `./artifacts`'s parent
   directory—guaranteeing the same filesystem/volume and eliminating `EXDEV`—and
   updates `~/.loom/store/v1/journal/<op-uuid>.loom-journal` with
   `stage_identity` and `phase = "staging"`. It then materializes the committed
   `root_tree_digest` into `./.loom-stage-<op-uuid>`: single-chunk files
   attempt CoW cloning via `BlobStore::try_clone_into` (falling back to
   verified copies), while the 4 multi-chunk shared libraries stream-assemble
   directly from chunks. Loom always verifies every staged file's digest
   against the committed tree (including cloned single-chunk files) and syncs
   all staged files and directories, concluding with a parent-directory
   durability barrier (`F_FULLFSYNC` on macOS).

4. **Final quiescence rescan and journaled swap:**
   Immediately before touching `./artifacts`, Loom performs a full no-follow
   rescan of `./artifacts` to confirm that no file was added, removed, or
   modified while staging was running. If anything changed, Loom deletes
   `./.loom-stage-<op-uuid>`, releases the `v1` pin reservation in
   `catalog.sqlite`, removes the temporary `.meta` export, clears the journal,
   and exits cleanly—leaving the user's newly edited `./artifacts` intact.
   Otherwise, Loom persists `phase = "staged"` to the journal and swaps
   `./artifacts` with `./.loom-stage-<op-uuid>`:
   - On Linux and macOS filesystems supporting atomic directory exchange
     (`renameat2(RENAME_EXCHANGE)` / `renameatx_np(RENAME_SWAP)`), the swap
     happens in a single atomic kernel operation with zero visibility gap.
   - On Windows and POSIX filesystems without atomic exchange, Loom executes a
     journaled two-rename sequence: `./artifacts` -> `./.loom-backup-<op-uuid>`
     (persist journal + sync parent), then `./.loom-stage-<op-uuid>` ->
     `./artifacts` (persist journal + sync parent).

5. **Finalize, verify backup, clean up, and report honest telemetry:**
   Once the verified stage directory is installed at `./artifacts`, Loom
   updates `snapshots/snap_01J....meta` to active pin state and promotes the
   reserved pin `v1` to an active **Tier 1 named pin** in `catalog.sqlite`
   (retaining `snapshots/snap_01J....meta` permanently on disk until
   `loom unpin v1`), verifies that the backup directory still matches the
   recorded original identity and `root_tree_digest`, transitions the journal
   to backup cleanup, removes the backup directory, syncs the parent directory,
   and deletes the journal file.

Loom prints observed facts—never guessed physical disk savings:

```text
Synced ./artifacts -> snapshot snap_01J9K7P2M4Q8R1S3T5V7W9X0Y2 (Tier 1 pin: v1)
  tree:       blake3:9a4f1c8e2d70...
  store:      48.2 MiB logical | 6.4 MiB new (19 chunks) | 41.8 MiB reused (94 chunks)
  reified:    330 cloned (11.6 MiB) | 0 copied (0 B) | 4 stream-assembled (36.6 MiB)
  cleanup:    complete
  elapsed:    0.84s
```

On an ext4 or NTFS volume where CoW cloning is unavailable, the `reified:` line
honestly shifts to `0 cloned (0 B) | 330 copied (11.6 MiB) | 4 stream-assembled
(36.6 MiB)`.

If the developer instead runs an **unnamed** `loom sync ./artifacts` (omitting
`--name`), Phases 1–4 execute identically—including the pre-touch snapshot and
`.meta` export so an interrupted sync can never lose data. Once Phase 5
finalizes cleanly, the unnamed snapshot enters **Tier 3** (budget-evictable
after remote-reconstructible recipe caches), its temporary `.meta` export is
removed right after backup deletion and before unlinking `.loom-journal`, and
Loom prints a one-line promotion hint:

```text
Synced ./artifacts -> snapshot snap_01J9K7P2M4Q8R1S3T5V7W9X0Y2 (Tier 3 unnamed)
  tree:       blake3:9a4f1c8e2d70...
  store:      48.2 MiB logical | 6.4 MiB new (19 chunks) | 41.8 MiB reused (94 chunks)
  reified:    330 cloned (11.6 MiB) | 0 copied (0 B) | 4 stream-assembled (36.6 MiB)
  cleanup:    complete
  elapsed:    0.84s
Hint: snapshot snap_01J9K7P2M4Q8R1S3T5V7W9X0Y2 is budget-evictable (Tier 3); run `loom pin snap_01J9K7P2M4Q8R1S3T5V7W9X0Y2 --name <tag>` to keep it permanently.
```

### Walkthrough: When `SIGKILL` Hits Mid-Swap

Now trace what happens when the same command is killed by `SIGKILL` (or an OOM
killer) right after `./artifacts` was renamed to `./.loom-backup-<op-uuid>` on
a two-rename platform, and **before** `./.loom-stage-<op-uuid>` could be
renamed into `./artifacts`.

At that moment:
- `./artifacts` does not exist.
- `./.loom-backup-<op-uuid>` holds the user's untouched original directory.
- `./.loom-stage-<op-uuid>` holds the verified replacement tree.
- `~/.loom/store/v1/journal/<op-uuid>.loom-journal` still exists (and its
  recorded `phase` may even still say `"staged"` if the kill arrived between
  the rename syscall and the journal write).

When the user next runs `loom recover`—or another `loom` command such as
`loom sync` or `loom gc`—Loom runs its automatic startup recovery check before
doing anything else:

1. Loom reads `~/.loom/store/v1/journal/<op-uuid>.loom-journal`, verifies its
   leading `blake3:<64-hex>` integrity checksum, and confirms the parent
   directory still matches `parent_identity`.
2. **Crucially, Loom does not trust `phase = "staged"`.** It inspects the live
   filesystem identities at `./artifacts`, `./.loom-backup-<op-uuid>`, and
   `./.loom-stage-<op-uuid>`.
3. Seeing that `./artifacts` is absent while `./.loom-backup-<op-uuid>` matches
   `source_identity`, Loom classifies the operation as **State 2 (Original
   Missing, Backup Intact)**:
   - It renames `./.loom-backup-<op-uuid>` back to `./artifacts` and syncs the
     parent directory.
   - It verifies `./.loom-stage-<op-uuid>` matches `stage_identity`, deletes
     it safely without following symlinks, and syncs the parent directory.
   - It releases the uncommitted `v1` pin reservation in `catalog.sqlite`
     (leaving the already committed snapshot `snap_01J...` in Tier 3,
     inspectable or pinnable via `loom pin`), removes the temporary `.meta`
     export, and deletes `.loom-journal`.
   - It always prints a concise recovery notice to `stderr` explaining that
     `./artifacts` was restored to its exact pre-sync state and that
     `loom sync ./artifacts --name v1` can be re-run cleanly.

If instead `SIGKILL` hit *after* the swap succeeded (`./artifacts` already
matches `stage_identity` and `phase` had already reached `"staged"` before the
swap, so post-swap user or Spotlight edits inside `./artifacts` do not trigger
a false ambiguity) but before pin finalization and backup deletion, recovery
classifies **State 3a (Verified Stage Installed)**: it idempotently finishes
activating the Tier 1 named pin `v1` (or finalizing an unnamed snapshot into
Tier 3), verifies the backup matches `source_identity` and `root_tree_digest`,
deletes the backup (and the temporary `.meta` for unnamed syncs), clears
`.loom-journal`, and prints a concise notice to `stderr`.

If a user manually intervened before running `loom`—for example, creating a
brand-new `./artifacts` directory themselves while `.loom-backup-<op-uuid>` was
still present—recovery observes an unknown directory identity at `./artifacts`
and enters **State 4 (Ambiguous)**. Loom touches nothing, deletes nothing,
keeps `reserved_tag` (`v1`) locked so a subsequent `loom sync --name v1` cannot
silently hijack it, keeps the snapshot pinned at Tier 1 against GC, and prints
the exact paths, identities, safe inspection steps, and how to clear the
journal with `loom recover --ack-manual <op-uuid>` once manually resolved.

### Mental Model: Four Rules That Make `sync` Safe

1. **Commit before touch:** Never rename or alter `<dir>` until chunks,
   `snapshots/<id>.meta`, `journal/<op-uuid>.loom-journal` (`phase =
   "preparing"`), and the `catalog.sqlite` commit are durably on disk in that
   strict order.
2. **Stay on the same volume:** Always check free space and stage in `<dir>`'s
   parent directory so the swap is a local metadata rename, never a
   cross-device copy.
3. **Inspect live identities, not stale phase strings:** Filesystem renames and
   journal writes cannot be one ACID transaction; recovery therefore decides
   what happened by reading OS directory identities on disk.
4. **Preserve everything on ambiguity:** Whenever live state does not cleanly
   match a known safe transition, stop immediately, keep GC roots and
   `reserved_tag` locked, and show the user the exact paths and manual
   acknowledgment command.

## Reference-Level Explanation

### 1. CLI Contract and Startup Recovery

#### `loom sync <dir> [--name <tag>] [--allow-lossy-metadata]`

- **`<dir>` (required):** Path to an existing local directory to ingest and
  replace in place. Leading/trailing slashes are normalized, and the final path
  component is inspected with a non-following `lstat`/reparse check so a
  symlink pointing to a directory is rejected rather than replaced.
- **`--name <tag>` (optional):** Attaches a unique human-readable pin name to
  the committed snapshot upon successful installation, promoting it to a
  **Tier 1 named pin** (protected by `snapshots/<id>.meta`, never auto-evicted
  until `loom unpin <tag|snapshot-id>`). Tag names must conform to RFC 0001's
  unified identifier rules (`^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`, excluding
  64-hex digests, reserved prefixes `blake3`/`b3`/`pin`/`lock`, and `snap_`
  prefixes). If `<tag>` already exists as an `'active'` or `'reserved'` row in
  `pins` (including a `reserved_tag` held locked by an unresolved State 4
  journal), `loom sync` fails closed before reading `<dir>`.
- **Unnamed `loom sync <dir>` (when `--name` is omitted):** Still commits a
  crash-recoverable snapshot plus checksummed `snapshots/<id>.meta` export and
  `.loom-journal` *before touching `<dir>`* so an interrupted sync can never
  lose data. Once the swap finalizes and backup cleanup completes cleanly
  (Section 8, Step 6), the unnamed snapshot enters **Tier 3** (budget-evictable
  after remote-reconstructible recipe caches), its temporary crash-recovery
  `.meta` export is unlinked right before deleting `.loom-journal`, and Loom
  prints a one-line hint showing how to `loom pin <snapshot-id> --name <tag>`
  if the user wants it permanent.
- **`--allow-lossy-metadata` (optional):** Explicit opt-in that overrides
  default fail-closed rejections for **Class 2** (security-policy/trust-boundary
  metadata, including owner-restricted Unix modes such as `0o600` that would
  widen under `umask`) and **Class 3** (application/user/desktop-shell) host
  metadata (Section 3), logging every dropped attribute or widened mode (path,
  class, and attribute/ACL/ADS/mode detail) to `stderr` before staging begins.
  This flag **never** overrides structural or integrity preconditions (CWD
  inside `<dir>`, hardlinks, nested mounts, special files, non-symlink reparse
  points, `setuid`/`setgid`/`sticky`/immutable flags, or path validity).
- **Exit semantics:** Distinct non-zero exit classes allow scripts and CI to
  differentiate clean aborts where `<dir>` is guaranteed untouched (precondition
  failure, tag collision, quiescence violation, pre-flight insufficient free
  space, pre-swap `ENOSPC`, pre-swap Windows sharing violation) from states
  requiring operator attention (ambiguous recovery state, post-swap deferred
  cleanup warning). All failure modes emit structured `miette` diagnostics
  containing the exact offending path, observed condition, confirmation of
  whether `<dir>` was modified, and concrete remediation steps.

#### `loom recover [--dry-run] [--op <uuid>] [--ack-manual <op-uuid>]`

`loom recover` resolves pending `journal/*.loom-journal` sync operations
(whereas `loom catalog rebuild`, specified in RFC 0002, restores a missing or
corrupt `catalog.sqlite` from `snapshots/*.meta` and live
`journal/*.loom-journal` files).

- Scans `~/.loom/store/v1/journal/` for pending `*.loom-journal` recovery
  journals (ordered by `op_uuid` timestamp, or filtered to `--op <uuid>`).
- With `--dry-run`, acquires a shared store lock (`LOCK_SH`), inspects live
  filesystem identities for each journal, classifies it into State 1–4, and
  prints the exact action Loom would take without mutating any file or catalog
  row.
- Without `--dry-run` or `--ack-manual`, acquires the exclusive store lock
  (`LOCK_EX`) and executes the identity-based recovery state machine (Section
  10) for every unambiguous journal (States 1–3), halting with a detailed
  `miette` diagnostic on any State 4 (Ambiguous) journal.
- With `--ack-manual <op-uuid>`, acquires the exclusive store lock (`LOCK_EX`)
  and dismisses a **State 4 (Ambiguous)** journal *only after* the operator has
  manually inspected and reconciled `<dir>` and any sibling `.loom-stage-*` /
  `.loom-backup-*` paths on disk. Loom verifies `<op-uuid>` corresponds to a
  State 4 journal, refuses to run `--ack-manual` against States 1–3 (which
  recover automatically), prints the dismissed paths, `snapshot_id`, and
  released `reserved_tag`, releases the locked `'reserved'` pin row in
  `catalog.sqlite`, transitions any unpinned in-flight snapshot out of
  `active_in_flight_ops` into Tier 3, explicitly **unlinks the temporary
  `snapshots/<snapshot_id>.meta`** (and syncs `snapshots/`, whenever
  `snapshot_id` has no remaining active Tier 1 pins so `loom gc` never sees a
  dangling `.meta`), and removes
  `~/.loom/store/v1/journal/<op-uuid>.loom-journal` (syncing `journal/`). The
  snapshot's chunks remain in the store so `loom checkout <snapshot_id>` and
  `loom pin <snapshot_id> --name <tag>` remain immediately available.
  `--ack-manual` never renames or deletes user or sibling directories on disk.

#### Automatic Startup Recovery Check

Startup recovery preserves RFC 0002's parallel checkouts and read-only store
support by never forcing `LOCK_EX` on clean read-mostly paths:

- **Mutating commands** (`sync`, `ingest`, `lock`, `pin`, `unpin`, `gc`):
  Acquire **`LOCK_EX`** on `~/.loom/store/v1/lock` and inspect
  `~/.loom/store/v1/journal/` for pending `*.loom-journal` files before
  performing their own work.
  - If any journal is in State 4 (Ambiguous), the command refuses to proceed
    and prints the `loom recover` diagnostic report (including the locked
    `reserved_tag` and `loom recover --ack-manual <op-uuid>` instructions).
    This guarantees `loom gc` and subsequent `loom sync` invocations never run
    against an unresolved ambiguous state.
  - For journals in States 1–3, startup recovery executes the deterministic
    transition automatically and **always** prints a concise notice to `stderr`
    identifying the `op_uuid`, target path, recovered state, and action taken
    (never mutating user directories silently). If a recovered operation
    targeted the same `<dir>` currently being passed to `loom sync` and rolled
    back (State 1 or 2), Loom proceeds cleanly with the new `loom sync` against
    the restored original.
- **Read-mostly commands** (`loom checkout`, `loom fetch`, `loom status`,
  `loom cache`, `loom verify`): Acquire **`LOCK_SH`** first and inspect
  `~/.loom/store/v1/journal/` non-mutatingly.
  - In the common case where no `*.loom-journal` file exists, the command stays
    under `LOCK_SH`, allowing parallel checkouts and read-only store mounts
    (RFC 0002) without contention.
  - **Only if a pending `*.loom-journal` exists** does the command release
    `LOCK_SH` (never attempting an in-place `LOCK_SH -> LOCK_EX` upgrade, which
    deadlocks on BSD/macOS/Windows), acquire `LOCK_EX`, re-check `journal/`,
    run startup recovery (executing States 1–3 with a `stderr` notice or
    halting on State 4), release `LOCK_EX`, and re-acquire `LOCK_SH` (re-checking
    catalog state before continuing). If the store is mounted read-only and
    cannot acquire a writable recovery lock, the command prints a prominent
    warning to `stderr` instructing the user to run `loom recover` on a
    writable mount and makes no mutations.

### 2. Store Locking, Three-Tier Durability, and GC Coordination

In MAP, `loom sync` holds an **exclusive** OS lock (`LOCK_EX` via `fs4`
`flock` / Windows `LockFileEx`) on `~/.loom/store/v1/lock` (RFC 0002) for the
duration of the operation, preventing concurrent `loom gc`, concurrent
`loom sync`, or competing mutators from racing on the store or on `pins`
reservations. Any opportunistic auto-GC triggered by `loom sync` runs *only
after* post-swap journal deletion, reusing `sync`'s already-held `LOCK_EX`
(RFC 0004).

Loom's three-tier durability model (`ax:explicit-durability-boundaries`) is
defined authoritatively in RFC 0002 (§4) and RFC 0004 (§5): **Tier 1** covers
explicit `.meta`-backed pins (`loom pin`, `loom ingest/sync --name <tag>`) and
active in-flight journals (`active_in_flight_ops`), never auto-evicted;
**Tier 2** protects artifacts referenced by live `loom.lock` files on disk
(`lockfile_roots`); and **Tier 3** covers budget-evictable caches (evicting
remote recipe caches before unnamed local snapshots).

Across process crashes, `loom sync` enforces GC safety through two layers:

1. **Pre-touch `.meta` export and journal:** Because commit-before-touch writes
   and fsyncs `snapshots/<id>.meta` and `journal/<op-uuid>.loom-journal`
   *before* committing `catalog.sqlite` or touching `<dir>`, **both named and
   unnamed syncs** are protected as Tier 1 crash-recoverable state while in
   flight.
2. **Active journal roots and pin locks:** Every `*.loom-journal` file in
   `~/.loom/store/v1/journal/` is an explicit `active_in_flight_ops` Tier 1 GC
   root. Even if a journal enters State 4 (Ambiguous) or `catalog.sqlite` is
   wiped and rebuilt via `loom catalog rebuild` (which replays both
   `snapshots/*.meta` and live `journal/*.loom-journal` files), `loom gc`
   treats every journaled `snapshot_id` and `root_tree_digest` as pinned and
   keeps any `'reserved'` pin locked until `loom recover --ack-manual
   <op-uuid>` clears the journal.

Once a sync finalizes cleanly:
- **`loom sync --name <tag>`** updates `snapshots/<id>.meta` to active pin
  state, promotes its `pins` row to `'active'` (**Tier 1 named pin**), and
  retains `snapshots/<id>.meta` permanently on disk until `loom unpin <tag|id>`.
- **Unnamed `loom sync`** transitions out of in-flight Tier 1 protection into
  **Tier 3** (budget-evictable after remote-reconstructible caches) and retains
  its temporary crash-recovery `snapshots/<id>.meta` through backup cleanup,
  unlinking it in Step 6 right before deleting `journal/<op-uuid>.loom-journal`
  so `snapshots/*.meta` strictly reflects permanent Tier 1 pins once idle.

### 3. Fail-Closed Preconditions

All preconditions are evaluated before writing any chunks or modifying `<dir>`.
Any violation aborts immediately with zero filesystem mutations and a `miette`
diagnostic citing the exact path and rule violated.

| Category | Precondition | Platform Check |
|---|---|---|
| Target kind | `<dir>` exists and is a real directory, not a symlink or reparse point | Unix `lstat` (`S_ISDIR`); Windows `GetFileAttributesW` (`FILE_ATTRIBUTE_DIRECTORY` and not `FILE_ATTRIBUTE_REPARSE_POINT`) |
| Non-root & writable parent | `<dir>` has a parent directory `P` distinct from `<dir>`, writable by the current user; `<dir>` is not `/`, a drive root (`C:\`), or a mount point (`dev(<dir>) == dev(P)`) | Unix `stat(P)` + `st_dev` equality; Windows `GetVolumePathNameW` + volume serial equality |
| CWD outside `<dir>` | Loom's own current working directory is neither `<dir>` nor inside `<dir>` (rejecting e.g. `loom sync .`, preventing Windows `ERROR_SHARING_VIOLATION` and Unix orphaned shell CWD; never overridable) | Canonicalize `std::env::current_dir()` and `<dir>` (resolving parent symlinks); fail closed if `cwd == <dir>` or `cwd` is a descendant of `<dir>` |
| Local filesystem | `<dir>` and `P` reside on a local filesystem with stable file identities (reject NFS, SMB/CIFS, WebDAV, SSHFS, and remote network shares) | Linux `statfs` (`f_type`); macOS `statfs` (`MNT_LOCAL`); Windows `GetDriveTypeW` (`DRIVE_FIXED` / `DRIVE_REMOVABLE`, rejecting `DRIVE_REMOTE`) |
| Disjoint from store | Canonicalized `<dir>` is neither equal to, inside, nor an ancestor of `~/.loom/store` | Canonical path prefix comparison after resolving `parent` symlinks |
| No nested mounts | Every descendant directory and file has the exact same device/volume ID as `<dir>` | Unix `st_dev`; Windows volume serial & `GetVolumePathNameW` check |
| No hardlinks | Every regular file has link count `== 1` | Unix `st_nlink == 1`; Windows `GetFileInformationByHandle` (`nNumberOfLinks == 1`) |
| Supported entry kinds only | Only regular files, directories, and valid relative symlinks (RFC 0001) are permitted; reject FIFOs, sockets, block/char devices, doors, whiteouts | Unix `S_IFMT`; Windows attributes & reparse tag inspection |
| No unsupported ACLs | Reject non-trivial POSIX/NFSv4/macOS ACLs and custom non-inherited Windows DACLs/SACLs (Class 2 host metadata; overridable only with `--allow-lossy-metadata`) | Linux `system.posix_acl_*` / `system.nfs4_acl`; macOS `acl_get_link_np(ACL_TYPE_EXTENDED)`; Windows security descriptor inspection |
| Host xattrs & Windows ADS | Classify every extended attribute and non-default NTFS/ReFS stream (`::$DATA` excluded) under the three-class host metadata boundary below: ignore Class 1 automatically; fail closed on Class 2 and Class 3 unless `--allow-lossy-metadata` is set | Linux `llistxattr`; macOS `listxattr(..., XATTR_NOFOLLOW)`; Windows `FindFirstStreamW` / `FindNextStreamW` (treating `ERROR_INVALID_PARAMETER` / `ERROR_NOT_SUPPORTED` on FAT32/exFAT volumes as no ADS present) |
| No non-symlink reparse points | Reject junctions, volume mount points, cloud placeholder files (e.g., OneDrive), and AppExecLinks (never overridable by `--allow-lossy-metadata`) | Windows `FSCTL_GET_REPARSE_POINT` tag check (`IO_REPARSE_TAG_SYMLINK` with relative flag only) |
| Representable permissions & flags | **Never overridable:** reject `setuid` (`0o4000`), `setgid` (`0o2000`), `sticky` (`0o1000`), immutable/append-only flags (`uchg`/`schg`, `FS_IMMUTABLE_FL`, `FS_APPEND_FL`), unreadable files, and non-writable/non-searchable directories. **Overridable via `--allow-lossy-metadata` (logged to `stderr`):** owner-restricted Unix modes (e.g., `0o600`, `0o700`) that would silently widen under the active process `umask` on round-trip | Unix `st_mode`, `st_flags` (macOS/BSD), `FS_IOC_GETFLAGS` (Linux); Windows read-only/system/hidden-conflict checks |
| RFC 0001 validity & target-volume projection | Reject non-UTF-8 names, empty names, `.`, `..`, `/`, `\`, NUL, duplicate exact byte names, absolute symlinks, symlinks escaping `<dir>` (including via symlink chains), and any path colliding on the current target volume (RFC 0001 storage validity + RFC 0002 target-volume projection) | RFC 0001 canonical path & symlink validator + RFC 0002 volume projection check |

#### Three-Class Host Metadata Boundary *(Tentative — Validate in Stage 3)*

Grounded in `ax:logical-identity-over-physical-layout`, RFC 0001's canonical
`Tree` intentionally excludes host-local metadata (timestamps, ownership, inode
identity, ACLs, extended attributes, and Alternate Data Streams). Replacing
`<dir>` in place therefore discards host metadata that is not part of the
canonical `Tree`. Neither extreme works well on real developer machines:
rejecting every xattr unconditionally breaks on modern macOS (where the kernel
automatically attaches non-removable bookkeeping attributes such as
`com.apple.provenance`) and on SELinux-enforcing Linux distributions such as
Fedora and RHEL (where the kernel synthesizes a default `security.selinux`
label on every file), whereas silently stripping all metadata could strip
security quarantines, Linux file capabilities, custom SELinux labels, or
application payload streams.

`loom sync` therefore partitions non-canonical host metadata into three
explicit classes:

| Class | Scope & Examples | Default `loom sync` Behavior | With `--allow-lossy-metadata` |
|---|---|---|---|
| **Class 1: Kernel-synthesized ambient bookkeeping** | `mtime`, `uid`/`gid`, inode identity, OS-injected non-removable bookkeeping xattrs (`com.apple.provenance`, `com.apple.macl` on macOS), and kernel-synthesized ambient default `security.selinux` file contexts on SELinux-enforcing Linux (Fedora/RHEL) | **Ignored automatically** (never causes rejection; not preserved across swap) | Ignored automatically |
| **Class 2: Security-policy & trust-boundary metadata** | `com.apple.quarantine` (macOS), Windows `Zone.Identifier` ADS, Linux `security.capability` (`setcap`), non-default/custom `security.selinux` contexts, POSIX/NFSv4/macOS/NTFS ACLs, and owner-restricted Unix modes (e.g., `0o600`) that widen under `umask` | **Fail closed** before touching `<dir>` with a `miette` diagnostic citing exact path, attribute/mode, and class | **Drop & log** every dropped attribute or widened mode (`path`, `class=security`, attribute/mode detail) to `stderr` before staging |
| **Class 3: Application/user payload & desktop-shell metadata** | Arbitrary `user.*` xattrs, `com.apple.ResourceFork`, custom NTFS ADS, and `com.apple.FinderInfo` | **Fail closed** before touching `<dir>` with a `miette` diagnostic citing exact path, attribute, and class | **Drop & log** every dropped attribute (`path`, `class=app/user`, attribute name) to `stderr` before staging |

Any unrecognized xattr namespace not explicitly listed in Class 1 is treated
conservatively as **Class 3** (fail closed by default, overridable with
`--allow-lossy-metadata` and logged). Structural impossibilities (`setuid`,
`setgid`, `sticky`, immutable/append-only flags, nested mounts, hardlinks,
special files, non-symlink reparse points, and CWD inside `<dir>`) are outside
this three-class metadata boundary and are **never** overridable by
`--allow-lossy-metadata`. **Tentative status:** This exact three-class line—in
particular placing `com.apple.FinderInfo` in Class 3 and keeping Class 1
strictly scoped to kernel-synthesized ambient bookkeeping (including ambient
default `security.selinux`)—is explicitly marked **tentative** for validation
during Stage 3 dogfooding (see Unresolved Questions).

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
- **Windows (`FileIdentity`):** `(volume_serial_64, file_id_128,
  file_attributes, n_links, file_size, last_write_time, change_time)` via
  `GetFileInformationByHandleEx(FileIdInfo)` (returning 64-bit volume serial +
  128-bit `FILE_ID_128`) plus `FileBasicInfo` and `FileStandardInfo`. **64-bit
  `GetFileInformationByHandle` fallback is forbidden on ReFS** (where 128-bit
  file IDs are mandatory; fail closed if `FileIdInfo` fails on ReFS, permitting
  64-bit fallback only on legacy non-ReFS volumes where `FileIdInfo` returns
  `ERROR_INVALID_PARAMETER` / `ERROR_NOT_SUPPORTED`).
- **Windows (`DirIdentity`):** `(volume_serial_64, file_id_128)` via
  `GetFileInformationByHandleEx(FileIdInfo)` (with the same ReFS prohibition on
  64-bit fallback).

#### Three-Stage Detection

1. **No-follow traversal and pre-read capture:** Walk `<dir>` using
   directory-handle-relative no-follow opens (`openat(dirfd, name, O_RDONLY |
   O_NOFOLLOW | O_CLOEXEC)` on Unix; handle-relative open with
   `FILE_FLAG_OPEN_REPARSE_POINT` on Windows) so a concurrent attacker or tool
   cannot swap a regular file into a symlink between `readdir` and `open`.
   Capture `FileIdentity` via `fstat` / `GetFileInformationByHandleEx` on the
   opened handle before reading. Read all files through bounded streaming I/O
   (never `unsafe mmap`, eliminating `SIGBUS` UB on concurrent truncation).
2. **Post-read verification:** At EOF, verify that total bytes read exactly
   equal the pre-read `size`, re-stat the open handle to verify `FileIdentity`
   is unchanged, and re-check via `fstatat(dirfd, name, AT_SYMLINK_NOFOLLOW)`
   (or Windows path re-open) that the directory entry still refers to the same
   `(dev, ino)` / `(volume_serial_64, file_id_128)`. Any mismatch aborts
   immediately before committing.
3. **Full final rescan before swap:** After sibling staging, verification, and
   fsync complete—and immediately before writing `phase = "staged"` and
   executing the first rename—perform a complete no-follow rescan of `<dir>`.
   Compare the sorted tree of entry names, entry kinds, symlink targets, and
   full `FileIdentity` tuples against the snapshot captured in Stage 1.
   - If *any* entry was added, deleted, renamed, modified, re-linked, or had
     its metadata altered: abort before any rename. Delete the owned sibling
     staging directory (syncing `parent`), release any `'reserved'` pin row in
     `catalog.sqlite`, unlink the temporary pre-touch
     `snapshots/<snapshot_id>.meta` export (syncing `snapshots/`), delete
     `journal/<op-uuid>.loom-journal` (syncing `journal/`), and exit with a
     quiescence-violation diagnostic. The already-committed unnamed snapshot
     remains stored in Tier 3 inside `~/.loom/store/v1/` (with its
     `snapshot_id` printed in the diagnostic so the user can inspect or
     `loom pin` it if desired), while `<dir>` retains the user's concurrent
     edits untouched.

**Residual window:** A tiny race window inherently remains between the final
rescan finishing and the kernel executing the rename syscall. No user-space
protocol without privileged filesystem snapshots can close that window
completely; Loom therefore documents quiescence as a required precondition and
treats this protocol as defense-in-depth.

### 5. Commit-Before-Touch Protocol

Before `<dir>` is touched (and before staging begins), Loom enforces the strict
four-step durability sequence matching RFC 0002's write-order invariant for
**both** named (`--name <tag>`) and unnamed `loom sync`:

1. **Chunks durable:** Every new FastCDC chunk is written and verified via
   `BlobStore::put_if_absent` (write temp file in `~/.loom/store/v1/tmp/`,
   verify digest, `fsync` temp file, atomic rename into
   `chunks/xx/<blake3>`, `fsync` shard directory).
2. **Independent `.meta` export durable:** Write and durably sync the
   checksummed `~/.loom/store/v1/snapshots/<snapshot_id>.meta` export (temp
   file + durable sync + atomic rename + durable sync of `snapshots/`
   directory, using `F_FULLFSYNC` on macOS) as defined in RFC 0002. The `.meta`
   file records the canonical `Tree` and `ChunkMap` closure, `snapshot_maps`
   selections, and—when `--name <tag>` is set—the reserved pin entry
   `{name: <tag>, state: "reserved", op_uuid: <op-uuid>}` so the in-flight
   snapshot and its reservation survive complete loss of `catalog.sqlite`.
3. **Initial recovery journal durable (`phase = "preparing"`):** Write and
   durably sync `~/.loom/store/v1/journal/<op-uuid>.loom-journal` (temp file +
   durable sync + atomic rename + durable sync of `journal/`, using
   `F_FULLFSYNC` on macOS) with `phase = "preparing"`, `parent_identity`,
   `source_identity`, `stage_identity = null`, `allow_lossy_metadata`,
   `snapshot_id`, `root_tree_digest`, and `reserved_tag`. Writing
   `.loom-journal` **before** Step 4 guarantees that a kill at any step can
   never strand an orphaned `'reserved'` pin in `catalog.sqlite` without a
   tracking journal.
4. **Catalog commit last:** Within a single SQLite transaction (`WAL`,
   `synchronous=FULL`, `foreign_keys=ON`, plus `PRAGMA fullfsync = ON` on
   macOS), insert canonical `ChunkMap` and `Tree` objects into
   `objects(kind, digest, bytes)` plus rebuildable relational indexes
   (`tree_edges`, `map_chunks`, `chunk_map_index`), insert the `snapshots` row
   (`snapshot_id`, `root_tree_digest`, `origin = 'local_sync'`, `created_at`,
   `logical_bytes`, `source_summary`), insert `snapshot_maps` rows for every
   non-empty file, and—if `--name <tag>` was passed—insert a `pins` row
   `(snapshot_id, name = <tag>, state = 'reserved', op_uuid = <op-uuid>,
   pinned_at)` enforcing uniqueness across all `'active'` and `'reserved'` pins
   (including pins locked by unresolved State 4 journals).

Only after Step 4 returns success may Loom run the pre-flight space check,
create the sibling staging directory, or touch anything in `parent(<dir>)`.
Upon clean post-swap finalization (Section 8), named syncs (`--name <tag>`)
update `snapshots/<snapshot_id>.meta` to active pin state and promote their
`pins` row to `'active'` (**Tier 1 named pin**, retaining `.meta` until
`loom unpin`), whereas unnamed syncs transition into **Tier 3** and keep their
temporary `snapshots/<snapshot_id>.meta` intact until Step 6 (after backup
deletion, right before unlinking `.loom-journal`).

### 6. Pre-Flight Space Check and Same-Volume Sibling Staging

Let `P = parent(<dir>)`, `target_name = file_name(<dir>)`, and `op_uuid` be a
freshly generated UUIDv7.

1. **Pre-flight free-space guardrail (`estimated_stage_bytes + 5%`):** Before
   creating `stage_path` or writing any staged files, Loom queries user-available
   free space on `P`'s filesystem via `statvfs` (`f_bavail * f_frsize` on Unix)
   or `GetDiskFreeSpaceExW` (`lpFreeBytesAvailableToCaller` on Windows).
   - Loom computes `estimated_stage_bytes` conservatively from the committed
     tree: on non-CoW volumes, volumes distinct from `~/.loom/store/v1/chunks/`,
     or volumes whose CoW capability cannot be confirmed ahead of time,
     `estimated_stage_bytes` equals the full `logical_bytes` of regular files
     plus directory/inode metadata overhead; on a confirmed same-volume CoW
     filesystem, `estimated_stage_bytes` still accounts for all multi-chunk
     files (which stream-assemble as independent blocks) plus metadata overhead.
   - If `available_bytes < ceil(estimated_stage_bytes * 1.05)`, Loom aborts
     immediately before creating any sibling directory, releases any
     `'reserved'` pin row in `catalog.sqlite`, unlinks the temporary pre-touch
     `snapshots/<snapshot_id>.meta` export (syncing `snapshots/`), deletes
     `journal/<op-uuid>.loom-journal` (syncing `journal/`), and emits a clear
     `miette` diagnostic reporting the target volume, required space
     (`estimated_stage_bytes + 5%`), observed available space, confirmation
     that `<dir>` was untouched, and remediation steps (free disk space or run
     `loom gc` if the store shares the volume).
   - This pre-flight check is an early guardrail, *not* a replacement for
     mid-staging `ENOSPC` handling (concurrent processes may consume free space
     after the check); full `ENOSPC` cleanup and rollback remain mandatory.
2. **Create staging directory & update journal to `phase = "staging"`:** Create
   empty sibling directory `stage_path = P / ".loom-stage-<op-uuid>"` using
   exclusive creation (`mkdir` without overwriting; fail closed on collision).
   Capture `stage_identity`, and atomically update
   `~/.loom/store/v1/journal/<op-uuid>.loom-journal` from `phase = "preparing"`
   to `phase = "staging"` with the populated `stage_identity` before
   materializing any files. Updating the journal at this point ensures that
   even a crash or `ENOSPC` mid-staging leaves a tracked, self-cleaning staging
   directory.
3. **Materialize verified tree:** Materialize `root_tree_digest` into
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
4. **Always verify and sync staged tree:** Confirm that every staged file's
   size, content digest, mode bit, and directory structure reconstruct
   `root_tree_digest` exactly. Because `loom sync` replaces `<dir>` in place
   (potentially the user's only copy), Loom **always verifies staged file
   digests before swap—including re-hashing cloned single-chunk files**
   produced by `BlobStore::try_clone_into` (distinct from `loom checkout`,
   which defaults to write-time trust with opt-in `--verify` per RFC 0002).
   Single-chunk files are bounded by FastCDC `max_size`, keeping verification
   fast while making pre-swap integrity airtight. No receipt or hidden marker
   files are written inside `stage_path` (preserving RFC 0002's clean-workspace
   invariant). Sync every staged regular file and subdirectory bottom-up using
   standard `fsync` (Unix) / `FlushFileBuffers` (Windows), sync `stage_path`,
   and execute the pre-swap parent-directory durability barrier on `P` (using
   `fcntl(parent_fd, F_FULLFSYNC)` on macOS rather than per-file `F_FULLFSYNC`,
   as specified in Section 9).

### 7. Durable Recovery Journal Specification

Journals live at `~/.loom/store/v1/journal/<op-uuid>.loom-journal` and are
always written atomically via temp file in `journal/` + durable sync + rename +
durable sync of `journal/` (using `F_FULLFSYNC` on macOS). Using the dedicated
`.loom-journal` extension (rather than `.json`) ensures generic JSON tools and
linters never choke on the leading checksum header line.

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
  "allow_lossy_metadata": false,
  "parent_path": "/Users/dev/project",
  "target_path": "/Users/dev/project/artifacts",
  "target_name": "artifacts",
  "stage_name": ".loom-stage-0194b8c2-7e10-7a3b-9c4d-2e5f6a7b8c9d",
  "backup_name": ".loom-backup-0194b8c2-7e10-7a3b-9c4d-2e5f6a7b8c9d",
  "parent_identity": { "unix": { "dev": 16777234, "ino": 8192041 } },
  "source_identity": { "unix": { "dev": 16777234, "ino": 8192108 } },
  "stage_identity":  { "unix": { "dev": 16777234, "ino": 8240519 } },
  "snapshot_id": "snap_01J9K7P2M4Q8R1S3T5V7W9X0Y2",
  "root_tree_digest": "blake3:9a4f1c8e2d70b1a4c3e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b",
  "reserved_tag": "v1",
  "source_summary": {
    "file_count": 334,
    "logical_bytes": 50541363
  }
}
```

#### Journal Fields

- **`schema_version`:** Must be `1`; unknown versions fail closed into State 4.
- **`op_uuid`:** UUIDv7 matching the journal filename `<op-uuid>.loom-journal`.
- **`phase`:** Progress hint (`"preparing"`, `"staging"`, `"staged"`,
  `"orig_moved_to_backup"`, `"swapped"`, `"finalized"`, `"cleaning_backup"`).
  **Recovery never trusts `phase` over live filesystem identities**; `phase`
  only establishes whether `stage_path` was already verified before swap
  (`phase != "staging"`) and whether backup cleanup was already authorized
  (`phase == "cleaning_backup"`).
- **`swap_strategy`:** One of `"atomic_exchange"`, `"two_rename_posix"`, or
  `"two_rename_windows"`. Under `"atomic_exchange"`, `backup_name` equals
  `stage_name` because the atomic exchange swaps the two directory entries in
  place; on fallback from Path A to Path B, both `swap_strategy` and
  `backup_name` are rewritten atomically before attempting Path B.
- **`allow_lossy_metadata`:** Boolean recording whether `--allow-lossy-metadata`
  was active for this sync so crash recovery applies the exact same metadata
  policy when verifying `TreeDigest(B) == root_tree_digest` on the backup slot.
- **`parent_identity`, `source_identity`, `stage_identity`:** Platform-tagged
  `DirIdentity` structs (`{ "unix": { "dev", "ino" } }` or `{ "windows": {
  "volume_serial", "file_id_128" } }`). `stage_identity` is `null` during
  `phase = "preparing"` (before sibling staging begins) and populated before
  entering `phase = "staging"`.
- **`snapshot_id`, `root_tree_digest`, `reserved_tag`:** Pinned GC roots and
  finalization metadata (`root_tree_digest` formatted as canonical
  `blake3:<64-lowercase-hex>`).

### 8. Journaled Swap Protocol

Immediately after Stage 3 of quiescence detection (final rescan of `<dir>`)
succeeds, Loom updates the journal to `phase = "staged"` (atomic write + durable
sync + sync `journal/`, using `F_FULLFSYNC` on macOS) and executes one of three
platform swap strategies:

#### Path A: Atomic Directory Exchange (Linux & macOS where supported)

- **Linux:** `renameat2(parent_fd, target_name, parent_fd, stage_name,
  RENAME_EXCHANGE)`.
- **macOS:** `renameatx_np(parent_fd, target_name, parent_fd, stage_name,
  RENAME_SWAP)` (supported on APFS and HFS+).
- **Fallback to Path B:** If the kernel or filesystem returns `ENOTSUP`,
  `EOPNOTSUPP`, `ENOSYS`, `EINVAL`, or `EXDEV`, Loom MUST atomically rewrite
  `journal/<op-uuid>.loom-journal` (temp + durable sync + rename + sync
  `journal/`) setting `swap_strategy = "two_rename_posix"` **and**
  `backup_name = ".loom-backup-<op-uuid>"` *before* attempting Path B.
- **Result:** In a single atomic kernel transition with **zero visibility gap**,
  `target_name` now points to `stage_identity` and `stage_name` (serving as
  `backup_name`) now points to `source_identity`.
- Immediately sync `parent_fd` (`fsync` on Linux; `F_FULLFSYNC` on macOS) and
  persist `phase = "swapped"`.

#### Path B: Journaled Two-Rename (POSIX fallback)

1. Verify `backup_name` does not exist in `parent_fd`. Rename `target_name ->
   backup_name` using `renameat2(..., RENAME_NOREPLACE)` on Linux or
   `renameatx_np(..., RENAME_EXCL)` on macOS when available, otherwise
   `renameat` after verifying absence under exclusive lock.
2. Sync `parent_fd` (`fsync` on Linux; `F_FULLFSYNC` on macOS) and persist
   `phase = "orig_moved_to_backup"`.
3. Rename `stage_name -> target_name` via `renameat`.
   - If Step 3 fails for any reason, immediately attempt rollback
     `backup_name -> target_name`, sync `parent_fd`, confirm
     `identity(target_name) == source_identity`, clean up `stage_name`, release
     any `'reserved'` pin row in `catalog.sqlite`, unlink the temporary
     `snapshots/<snapshot_id>.meta` export (syncing `snapshots/`), remove
     `journal/<op-uuid>.loom-journal` (syncing `journal/`), and return the
     error. If rollback itself fails, leave the journal intact and direct the
     user to `loom recover`.
4. Sync `parent_fd` (`fsync` on Linux; `F_FULLFSYNC` on macOS) and persist
   `phase = "swapped"`.

**Visibility gap acknowledgment:** Between Step 1 and Step 3, `<dir>` briefly
does not exist at `target_path`. Any concurrent process observing `<dir>`
(already outside the quiescence precondition) can see `ENOENT` during that
window.

#### Path C: Windows Same-Volume Write-Through Two-Rename

Windows lacks a portable unprivileged atomic directory exchange API across NTFS
and ReFS. Loom therefore uses `MoveFileExW` with `MOVEFILE_WRITE_THROUGH` only—
explicitly **omitting** `MOVEFILE_REPLACE_EXISTING` (never overwrite an
existing entry) and **omitting** `MOVEFILE_COPY_ALLOWED` (never fall back to a
non-atomic cross-volume copy). Exact `MOVEFILE_WRITE_THROUGH` behavior on
same-volume directory renames across NTFS and ReFS will be empirically
validated in Stage 2 alongside RFC 0002's Windows 11 Dev Drive ReFS cloning
probe:

1. Verify `backup_path` does not exist. Call
   `MoveFileExW(target_path, backup_path, MOVEFILE_WRITE_THROUGH)`.
   - On `ERROR_SHARING_VIOLATION` (32) or `ERROR_ACCESS_DENIED` (5): `<dir>`
     was never moved. Clean up owned `stage_path`, release any `'reserved'` pin
     row in `catalog.sqlite`, unlink the temporary
     `snapshots/<snapshot_id>.meta` export (syncing `snapshots/`), delete
     `journal/<op-uuid>.loom-journal` (syncing `journal/`), and emit an
     actionable `miette` diagnostic stating that an open handle prevented
     moving `<dir>` (noting common causes: open shell inside `<dir>`,
     editor/IDE, Explorer window, or antivirus scanner) and confirming `<dir>`
     was left untouched.
2. Persist `phase = "orig_moved_to_backup"` in the journal (and attempt parent
   directory handle flush where permitted).
3. Call `MoveFileExW(stage_path, target_path, MOVEFILE_WRITE_THROUGH)` (with a
   short bounded retry loop for transient antivirus locks on newly staged
   files).
   - If Step 3 still fails (e.g., persistent `ERROR_SHARING_VIOLATION` /
     `ERROR_ACCESS_DENIED`): immediately restore
     `MoveFileExW(backup_path, target_path, MOVEFILE_WRITE_THROUGH)` with
     bounded retry. If restore succeeds, verify `identity(target_path) ==
     source_identity`, delete `stage_path`, release any `'reserved'` pin row in
     `catalog.sqlite`, unlink the temporary `snapshots/<snapshot_id>.meta`
     export (syncing `snapshots/`), delete `journal/<op-uuid>.loom-journal`
     (syncing `journal/`), and report the sharing violation cleanly. If restore
     is also blocked, preserve the journal untouched and instruct the user to
     close open handles and run `loom recover`.
4. Persist `phase = "swapped"` in the journal.

#### Post-Swap Finalization and Owned Backup Cleanup (All Paths)

1. Finalize the committed snapshot (idempotently):
   - **If `--name <tag>` was specified:** Atomically rewrite and durably sync
     `snapshots/<snapshot_id>.meta` with `{name: <tag>, state: "active",
     op_uuid: null}` *first* (preserving RFC 0002's `.meta`-before-SQLite
     invariant), then in `catalog.sqlite` (`synchronous=FULL`, plus `PRAGMA
     fullfsync = ON` on macOS) promote the `pins` row for
     `(snapshot_id, name = <tag>)` from `'reserved'` to `'active'`
     (`op_uuid = NULL`). `snapshots/<snapshot_id>.meta` remains permanently on
     disk until `loom unpin`.
   - **If `--name` was omitted:** Finalize the unnamed snapshot as **Tier 3**
     in `catalog.sqlite` (no `pins` row), **keeping the temporary
     `snapshots/<snapshot_id>.meta` intact on disk until Step 6** (after backup
     cleanup completes) so a catalog wipe or crash before Step 6 never strands
     an active journal without its `.meta` export.
2. Persist `phase = "finalized"` in the journal.
3. Inspect the backup slot (`backup_name`, or `stage_name` under
   `atomic_exchange`): verify it matches `source_identity`, resides on
   `parent_identity`'s volume, and its contents/metadata are unchanged by
   verifying `TreeDigest(B) == root_tree_digest` (honoring
   `journal.allow_lossy_metadata`).
4. Persist `phase = "cleaning_backup"` in the journal. This transition records
   that finalization succeeded and recursive deletion of the owned backup
   directory is now authorized (so if deletion is interrupted mid-tree,
   recovery knows why the backup is partial and may safely resume deleting it).
5. Recursively delete the backup directory using no-follow directory traversal,
   then sync `parent_fd` (POSIX; `F_FULLFSYNC` on macOS).
   - If deletion fails due to a transient lock (e.g., Windows antivirus holding
     a file inside `.loom-backup-<op-uuid>`), keep the journal at
     `phase = "cleaning_backup"`, report `cleanup: pending (<backup_path>)` in
     telemetry, and let the next `loom recover` or startup check finish
     cleanup once the lock clears.
6. **Final cleanup (unnamed `.meta` then journal):**
   - If `--name` was omitted (and `snapshot_id` has no active Tier 1 pins),
     unlink the temporary `snapshots/<snapshot_id>.meta` and sync `snapshots/`
     (`F_FULLFSYNC` on macOS).
   - Delete `~/.loom/store/v1/journal/<op-uuid>.loom-journal` and sync
     `journal/` (`F_FULLFSYNC` on macOS).

### 9. Process-Crash vs. Power-Loss Durability Boundaries

RFC 0003 distinguishes two durability domains explicitly
(`ax:portability-and-reality-first`):

- **Process-crash recovery (guaranteed on all platforms):** Survives `SIGKILL`,
  `SIGABRT`, Rust panics, and OOM kills after any syscall or SQLite
  transaction. Because the OS kernel maintains coherent page-cache and
  directory-entry state across process termination, every interrupted point is
  deterministically resolved by the Section 10 state machine.
- **Power-loss and kernel-panic recovery (platform- and hardware-bounded):**
  On macOS, POSIX `fsync(2)` flushes only to the drive's volatile write cache
  rather than guaranteeing physical media persistence; true media persistence
  requires `fcntl(fd, F_FULLFSYNC)`. Calling `F_FULLFSYNC` on every staged file
  in a 10,000-file tree on APFS is prohibitively slow, so RFC 0003 settles on
  **barrier-only `F_FULLFSYNC` on macOS**:
  - Staged regular files and staged subdirectories use standard `fsync(2)`.
  - `fcntl(fd, F_FULLFSYNC)` is enforced at every durability barrier:
    1. `snapshots/<id>.meta` exports and `snapshots/` directory sync;
    2. recovery journal writes (`journal/<op-uuid>.loom-journal`) and `journal/`
       directory sync;
    3. SQLite WAL commits (`synchronous=FULL` with `PRAGMA fullfsync = ON`);
    4. pre-swap and post-swap `parent_fd` directory barriers.

| Platform & Filesystem | Sync Primitives Used | Process-Crash Guarantee (`SIGKILL`/OOM) | Power-Loss / Kernel-Panic Guarantee |
|---|---|---|---|
| **Linux (`ext4`, `Btrfs`, `XFS`)** | `fsync` on chunks, `.meta`, journals, staged files/dirs, and `parent_fd`; SQLite `WAL` + `synchronous=FULL` | **Full deterministic recovery** via States 1–3 (or fail-closed State 4 on external interference) | **Ordered barrier durability** whenever mount options and storage hardware honor write barriers / FUA |
| **macOS (`APFS`)** | Standard `fsync` on staged files/subdirs; **barrier-only `F_FULLFSYNC`** on `.meta` exports, journals, SQLite (`PRAGMA fullfsync = ON`), and pre-/post-swap `parent_fd` barriers | **Full deterministic recovery** via States 1–3 (or fail-closed State 4 on external interference) | **Barrier-ordered media persistence** for committed store state, journals, and swap boundaries (APFS COW transaction + `F_FULLFSYNC` flushes drive write cache at each barrier before exposing the swap) |
| **Windows (`NTFS`, `ReFS`)** | `FlushFileBuffers` on chunks, `.meta`, journals, staged files, and SQLite (`synchronous=FULL`); `MoveFileExW` with `MOVEFILE_WRITE_THROUGH` | **Full deterministic recovery** via States 1–3 (or fail-closed State 4 on external interference) | **Volume metadata consistency, weaker cross-directory ordering:** NTFS/ReFS journals keep volume structure intact, but unprivileged directory-handle flushing can be restricted or ignored by drivers, so cross-file rename/journal ordering across sudden power loss is weaker than POSIX `fsync(dir_fd)` / `F_FULLFSYNC` |

Across all operating systems, no unprivileged user-space binary can defeat
storage hardware that lies about cache flushes or filesystems mounted with
barriers disabled.

### 10. Identity-Based Crash Recovery State Machine

Recovery begins by reading `~/.loom/store/v1/journal/<op-uuid>.loom-journal`
and verifying:
1. Line 1's `blake3:<64-lowercase-hex>` matches the BLAKE3 digest of the JSON
   body.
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
X=Stage`; post-swap is `T=Stage, X=Source`. When `phase == "preparing"`,
`stage_identity` is `null` because sibling staging has not begun yet.)*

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
             v                             v                    If phase=="staging":
      [STATE 1: ABORT]            [STATE 2: RESTORE]              verify TreeDigest(T)
      - Delete owned S            - Rename B -> T               Idempotent DB/pin commit
      - Release pin               - fsync(parent)               Verify TreeDigest(B)
      - Unlink temp .meta         - Delete owned S              Set cleaning_backup
      - Clear journal             - Release pin                          |
                                  - Unlink temp .meta                    v
                                  - Clear journal               [STATE 3: FINISH]
                                                                - If B == Source:
                                                                    delete owned B
                                                                    fsync(parent)
                                                                - If unnamed: unlink
                                                                    temp .meta
                                                                - Clear journal

             * Any other combination, identity mismatch, digest mismatch,
               or corrupt journal -> [STATE 4: AMBIGUOUS — PRESERVE ALL] *
```

#### Exact Classification Table

| State | Live Filesystem Condition | Recovery Action |
|---|---|---|
| **State 1: Original Intact** | `T == Source`, and either (`two_rename_*`: `B == Absent`, `S ∈ {Stage, Absent}`) or (`atomic_exchange`: `X ∈ {Stage, Absent}`) — including `phase == "preparing"` where `stage_identity == null` and `S == Absent` (or an empty dir at `stage_name`, removable only via `rmdir`) | Abort sync. If `S == Stage` (or `X == Stage`), recursively delete owned stage dir (no-follow) and sync `parent` (or `rmdir` an empty `stage_name` if `phase == "preparing"`). Idempotently release any `'reserved'` pin row for `op_uuid` in `catalog.sqlite`, unlink the temporary pre-touch `snapshots/<snapshot_id>.meta` export (if `snapshot_id` has no active Tier 1 pins) and sync `snapshots/`, keeping any committed snapshot available in Tier 3 for `loom checkout` / `loom pin`. Delete `.loom-journal` and sync `journal/`. Always emit a concise recovery notice to `stderr`. |
| **State 2: Original Missing, Backup Intact** | `T == Absent`, `B == Source`, `S ∈ {Stage, Absent}` (`two_rename_*` only) | Restore `B -> T`, sync `parent`, verify `identity(T) == Source`. If `S == Stage`, recursively delete owned `S` and sync `parent`. Idempotently release any `'reserved'` pin row for `op_uuid` in `catalog.sqlite`, unlink the temporary pre-touch `snapshots/<snapshot_id>.meta` export (if no active Tier 1 pins) and sync `snapshots/` (keeping the committed snapshot in Tier 3). Delete `.loom-journal` and sync `journal/`. Always emit a concise recovery notice to `stderr`. |
| **State 3a: Stage Installed (Pre-Cleanup)** | `T == Stage`, `phase ∈ {"staging", "staged", "orig_moved_to_backup", "swapped", "finalized"}`, and either (`two_rename_*`: `B ∈ {Source, Absent}`, `S == Absent`) or (`atomic_exchange`: `X ∈ {Source, Absent}`) | **Only when `phase == "staging"`**, re-verify `TreeDigest(T) == journal.root_tree_digest` (if mismatch -> **State 4**); when `phase ∈ {"staged", "orig_moved_to_backup", "swapped", "finalized"}`, `stage_path` was already verified and fsynced before `phase = "staged"` was persisted, so post-swap user or Spotlight edits inside `T` do **not** trigger a false State 4. Idempotently finalize the snapshot in `catalog.sqlite`: if `reserved_tag` is set, ensure `snapshots/<id>.meta` records the active pin first and idempotently promote `pins.state = 'active', op_uuid = NULL` (retaining `.meta`); if unnamed, keep temporary `.meta` until after backup deletion. If backup slot (`B` or `X`) `== Source`, verify it is unchanged via `TreeDigest(B) == journal.root_tree_digest` honoring `journal.allow_lossy_metadata` (if mismatch -> **State 4**), persist `phase = "cleaning_backup"`, delete owned backup (no-follow), and sync `parent`. If unnamed (and no active Tier 1 pins), unlink temporary `snapshots/<id>.meta` and sync `snapshots/`. Delete `.loom-journal` and sync `journal/`. Always emit a concise recovery notice to `stderr`. |
| **State 3b: Stage Installed (Resuming Cleanup)** | `T == Stage`, `phase == "cleaning_backup"`, and either (`two_rename_*`: `B ∈ {Source, Absent}`, `S == Absent`) or (`atomic_exchange`: `X ∈ {Source, Absent}`) | Finalization and backup deletion were already authorized. Do *not* require `T` to still match `root_tree_digest` (the user may have edited their active directory since swap) and do *not* require backup to be complete (an earlier kill may have deleted part of it). Confirm backup slot (`B` or `X`) still has `source_identity` if present (if `Other` -> **State 4**), resume deleting owned backup, and sync `parent`. If unnamed (`reserved_tag == null` and no active Tier 1 pins), idempotently unlink temporary `snapshots/<id>.meta` and sync `snapshots/`. Delete `.loom-journal` and sync `journal/`. Always emit a concise recovery notice to `stderr`. |
| **State 4: Ambiguous** | Any other combination—including corrupt journal, missing/changed `parent_identity`, `Other` identity in `T`/`B`/`S`, both `T` and `B` missing, digest mismatch on `T` when `phase == "staging"`, or unexpected modification of `B` (`TreeDigest(B) != root_tree_digest`) | **Preserve everything untouched.** Do not rename or delete any directory, do not delete `.loom-journal`, keep `snapshot_id`/`root_tree_digest`/`snapshots/<id>.meta` pinned at Tier 1 against GC, and **keep `reserved_tag` locked** in `pins` (`state = 'reserved'`) so a competing `loom sync --name <tag>` cannot hijack it. Emit a `miette` report listing the journal path, `op_uuid`, locked `reserved_tag` (if any), exact paths and observed vs. expected identities for `parent`/`target`/`backup`/`stage`, the safe `snapshot_id` recoverable via `loom checkout`, and instructions to resolve manually and then dismiss the journal via `loom recover --ack-manual <op-uuid>`. |

**Interrupted cleanup invariant:** Recursive deletion during recovery *only*
operates on a directory whose top-level `DirIdentity` matches the recorded
`stage_identity` (States 1–2) or `source_identity` (State 3) on
`parent_identity`'s volume, and always uses handle-relative no-follow traversal
so a symlink inside the directory can never redirect deletion outside it.

### 11. Honest Telemetry Contract

Upon completion, `loom sync` emits observed operational metrics only:

- **Identity & durability tier:** `snapshot_id`, optional Tier 1 pin `tag`
  (or `Tier 3 unnamed`), `root_tree_digest`.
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
- **Dropped lossy metadata (when `--allow-lossy-metadata` is used):** Exact
  count of dropped Class 2 and Class 3 attributes (in addition to the per-entry
  attribute log emitted to `stderr`).
- **Operational status:** `elapsed` wall-clock duration and `cleanup` status
  (`complete` or `pending (<backup_path>)`).
- **Unnamed promotion hint:** When `--name <tag>` was omitted, print a single
  trailing hint line showing `loom pin <snapshot-id> --name <tag>` so users
  know the unnamed snapshot is Tier 3 budget-evictable and how to make it a
  permanent Tier 1 pin.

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
| **Process kill (`SIGKILL`) — Pre-commit & preparing** | (a) Mid chunk write; (b) after `snapshots/<id>.meta` write before `.loom-journal` write; (c) after `.loom-journal` (`phase = "preparing"`) before or after `catalog.sqlite` commit | `<dir>` untouched; no kill point can ever leak an orphaned `'reserved'` pin in `catalog.sqlite` without a `.loom-journal`. (a) unreferenced chunks reclaimable by `loom gc`; (b) no DB pin leaked, unindexed `.meta` fails closed into `loom catalog rebuild`; (c) State 1 recovery idempotently releases any `'reserved'` pin, unlinks temporary `.meta`, clears `.loom-journal`, emits `stderr` notice |
| **Process kill — During staging** | Mid file materialization inside `.loom-stage-<op-uuid>` (`phase = "staging"`) | State 1 recovery deletes owned `.loom-stage-*`, releases `'reserved'` pin, unlinks temporary `.meta`, clears `.loom-journal`, emits `stderr` notice; `<dir>` untouched |
| **Process kill — Pre-swap** | After `phase = "staged"`, before first rename | State 1 recovery aborts cleanly, deletes stage, releases `'reserved'` pin, unlinks temporary `.meta`, clears `.loom-journal`, emits `stderr` notice; `<dir>` untouched |
| **Process kill — Stale phase after `orig -> backup`** | Immediately after `orig -> backup` rename, *before* updating journal from `"staged"` to `"orig_moved_to_backup"` | Proves recovery ignores stale `phase`: State 2 restores `backup -> orig`, deletes stage, releases `'reserved'` pin, unlinks temporary `.meta`, clears `.loom-journal`, emits `stderr` notice |
| **Process kill — Mid two-rename** | After `phase = "orig_moved_to_backup"`, before `stage -> orig` | State 2 restores `backup -> orig`, cleans stage, releases `'reserved'` pin, unlinks temporary `.meta`, clears `.loom-journal`, emits `stderr` notice |
| **Process kill — Stale phase after swap (+ post-swap edit in `<dir>`)** | Immediately after `stage -> orig` (or `RENAME_EXCHANGE` / `RENAME_SWAP`), *before* updating journal to `"swapped"`, with a concurrent user/Spotlight write inside active `<dir>` | Proves State 3a does not falsely trigger State 4 once `phase` reached `"staged"`: State 3a idempotently finalizes DB & Tier 1 pin (or Tier 3 transition), verifies `TreeDigest(B) == root_tree_digest` honoring `journal.allow_lossy_metadata`, deletes backup (and temporary `.meta` for unnamed syncs), clears `.loom-journal`, emits `stderr` notice |
| **Process kill — Pre-cleanup** | After `phase = "finalized"`, before deleting backup | State 3a idempotently confirms finalization, verifies `TreeDigest(B) == root_tree_digest`, transitions to `cleaning_backup`, deletes backup (and temporary `.meta` for unnamed syncs in Step 6), clears `.loom-journal`, emits `stderr` notice |
| **Process kill — Mid backup deletion** | After deleting half of backup entries (`phase = "cleaning_backup"`), plus user edits a file inside active `<dir>` | State 3b resumes deleting owned backup without falsely flagging active `<dir>` edits as ambiguous; unlinks temporary `.meta` for unnamed syncs; clears `.loom-journal`, emits `stderr` notice |
| **Process kill — Post-cleanup** | After backup deleted, before temporary `.meta` / `.loom-journal` unlinked | State 3b sees `B == Absent`, idempotently unlinks temporary `.meta` (if unnamed), clears `.loom-journal` cleanly, emits `stderr` notice |
| **Pre-flight insufficient free space** | Target volume available space below `estimated_stage_bytes + 5%` (`statvfs` / `GetDiskFreeSpaceExW`) | Aborts before creating `.loom-stage-*`; `<dir>` untouched; `'reserved'` pin released, temporary `.meta` and `"preparing"` `.loom-journal` cleaned; clear `miette` diagnostic reports required vs. available bytes |
| **Disk full (`ENOSPC`)** | During chunk write; during `.meta` export; during sibling staging; during journal write | `<dir>` untouched; temp/staging files cleaned; `miette` identifies whether store volume or target volume ran out of space |
| **Windows sharing violation** | Open file handle inside `<dir>` during `orig -> backup`; handle inside `stage` during `stage -> orig`; handle inside `backup` during cleanup | Pre-swap lock aborts leaving `<dir>` untouched; mid-swap lock rolls back `backup -> orig`; cleanup lock finalizes sync with `cleanup: pending` and completes on `loom recover` |
| **Concurrent mutation** | Modify file mid-read; add/delete/modify file during staging | Caught by post-read check or final rescan; `<dir>` untouched with user's edits preserved; stage cleaned; `'reserved'` pin released; temporary `.meta` and `.loom-journal` removed |
| **Concurrent `loom gc` & parallel readers** | Live `loom gc` alongside `loom sync`; parallel `loom checkout` under `LOCK_SH` with empty `journal/`; `loom gc` immediately after crash at every boundary (including State 4 Ambiguous) | Live `gc` serialized by `LOCK_EX`; parallel checkouts proceed under `LOCK_SH` when `journal/` is empty; post-crash `gc` runs recovery first and never collects any chunk referenced by a Tier 1 pin or active `.loom-journal` |
| **Ambiguous external interference** | After crash in State 2, user creates a new directory at `<dir>`; or replaces `backup` with another directory; or truncates `.loom-journal` | State 4 triggers; zero files renamed or deleted; `.loom-journal` and Tier 1 GC roots preserved; `'reserved'` pin stays locked against a second `loom sync --name <tag>` until `loom recover --ack-manual <op-uuid>` releases it, unlinks temporary `.meta`, and removes `.loom-journal` |
| **Catalog wipe after commit (including State 4)** | Delete `catalog.sqlite` mid-sync (named or unnamed), during an unresolved **State 4 (Ambiguous)** journal, or after finalization of a `--name <tag>` Tier 1 pin | `loom catalog rebuild` restores snapshots and pins from `snapshots/<id>.meta` **and replays live `journal/*.loom-journal` files**, preserving State 4 `'reserved'` pins and active GC roots intact; `loom checkout <snapshot_id>` reproduces `<dir>` bit-for-bit |

## Drawbacks

1. **Peak disk space amplification during staging:** Keeping `<dir>` intact
   while staging `.loom-stage-<op-uuid>` alongside it on the same volume means
   syncing a large directory of multi-chunk files (or syncing on non-CoW
   filesystems like ext4/NTFS) temporarily requires up to ~2× `<dir>`'s size on
   the target volume—and up to ~3× if `~/.loom/store` shares that volume and
   all chunks are brand new. The pre-flight `estimated_stage_bytes + 5%` check
   catches tight volumes early before staging begins, at the modest cost of
   rejecting syncs when free space is razor-thin.
2. **Latency of full verification and fsync barriers:** Streaming ingest, full
   staging, post-stage digest verification, directory/file sync barriers, and
   the final quiescence rescan make `loom sync` significantly slower than an
   unsafe in-place rewrite or hardlink pass.
3. **Friction from fail-closed Class 2 & Class 3 metadata checks:** Although
   Class 1 ambient OS bookkeeping (such as `mtime`, macOS
   `com.apple.provenance`, and ambient default `security.selinux` labels on
   Fedora/RHEL) is ignored automatically, real developer directories still
   routinely carry Class 2 security-policy metadata (`com.apple.quarantine`,
   `Zone.Identifier`, owner-restricted `0o600` modes), Class 3 desktop-shell
   metadata (`com.apple.FinderInfo`), or hardlinked package caches (e.g., `pnpm`
   or Git object links). Failing closed protects users from silent
   trust-boundary or data loss, at the cost of requiring explicit
   `--allow-lossy-metadata` (for Classes 2–3) or rejecting structural
   incompatibilities.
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

### Alternative 6: Blanket xattr Rejection vs. Silent Metadata Stripping

**Steelman:** Rejecting *all* extended attributes unconditionally is simpler to
implement and audit, while silently stripping all non-canonical metadata makes
`loom sync` feel frictionless on macOS and Windows downloads.

**Why rejected:** Modern macOS attaches kernel-synthesized non-removable
attributes (`com.apple.provenance`, `com.apple.macl`) to ordinary files, and
SELinux-enforcing Linux distributions (Fedora/RHEL) synthesize default
`security.selinux` labels on every file, making blanket xattr rejection
unworkable in practice. Conversely, silently stripping security-policy metadata
(`com.apple.quarantine`, `Zone.Identifier`, `security.capability`, custom
SELinux contexts, ACLs, owner-restricted modes) or user payload streams
(`user.*`, `com.apple.ResourceFork`) violates user trust and can destroy real
data. The tentative three-class boundary grounded in
`ax:logical-identity-over-physical-layout`—paired with explicit, logged
`--allow-lossy-metadata`—preserves safety by default without breaking on
ambient OS bookkeeping.

### Alternative 7: Per-Staged-File `F_FULLFSYNC` on macOS

**Steelman:** Calling `fcntl(fd, F_FULLFSYNC)` on every staged file in
`.loom-stage-<op-uuid>` eliminates any distinction between file-level flushes
and directory barriers on APFS.

**Why rejected:** On APFS, every `F_FULLFSYNC` forces a full drive write-cache
flush. Across a 10,000-file toolchain or SDK tree, per-file `F_FULLFSYNC`
introduces multi-second to tens-of-seconds stalls while providing no stronger
pre-swap ordering than calling `fsync(2)` on staged files/directories followed
by a single `F_FULLFSYNC` barrier on `parent_fd` before executing the swap
(alongside `F_FULLFSYNC` on `.meta` exports, journals, and SQLite WAL commits).

### Alternative 8: Do Nothing (Ship Only `loom ingest` + `loom checkout`)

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
- **Linux `renameat2(RENAME_EXCHANGE)` and macOS `renameatx_np(RENAME_SWAP)`:**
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

### During Stage 2 (Implementation Details)

- **Windows transient-lock retry parameters:** Exact retry count and backoff
  schedule for `ERROR_SHARING_VIOLATION` / `ERROR_ACCESS_DENIED` on
  `stage -> target` rename, rollback restore, and post-swap backup deletion.
- **Windows `MOVEFILE_WRITE_THROUGH` empirical validation:** Empirically verify
  `MoveFileExW(..., MOVEFILE_WRITE_THROUGH)` behavior on same-volume directory
  renames across NTFS and Windows 11 Dev Drive ReFS alongside RFC 0002's ReFS
  cloning validation probe.
- **Optional `birthtime` / `creation_time` in `DirIdentity`:** With Windows
  standardized on `GetFileInformationByHandleEx(FileIdInfo)` (64-bit volume
  serial + 128-bit `FILE_ID_128`, forbidding 64-bit fallback on ReFS), decide
  whether adding `birthtime`/`creation_time` to `DirIdentity` is worthwhile to
  further reduce theoretical inode-reuse risk on Unix and NTFS.

### In Stage 3 (Real-Use Observation)

- **Three-class host metadata boundary validation:** Validate in Stage 3
  dogfooding whether the tentative three-class split (Section 3)—in particular
  keeping `com.apple.FinderInfo` in Class 3, `com.apple.quarantine` /
  `Zone.Identifier` / `security.capability` / custom `security.selinux` /
  owner-restricted modes in Class 2, and Class 1 scoped to
  `com.apple.provenance` / `com.apple.macl` / ambient default
  `security.selinux`—causes excessive false-positive rejections on real macOS,
  Linux, and Windows developer trees or requires adding newly observed
  kernel-synthesized OS xattrs to Class 1.
- **Quiescence false-positive rate in daily developer use:** Observe how often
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
- **Multi-chunk CoW acceleration (RFC 0002 Stage 3 Gate 3 (optional bounded
  accelerator)):** If real workloads justify an optional bounded whole-file CoW
  accelerator, repeated `loom sync` runs on large unchanged multi-chunk files
  could clone directly instead of stream-assembling, reducing both sync latency
  and peak staging disk usage.
- **Machine-readable telemetry (`--json`):** Structured JSON output for `loom
  sync` telemetry and `loom recover --dry-run` in automated CI environments.


