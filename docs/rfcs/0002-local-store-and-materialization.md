---
stage: available
axioms:
  - ax:independence-over-aliasing
  - ax:explicit-durability-boundaries
  - ax:optional-acceleration
  - ax:portability-and-reality-first
requires:
  - 0001 >= accepted
---

# RFC 0002: Local Chunk Store, Catalog, and Safe Materialization

## Summary

This RFC defines Loom's local storage layout (`~/.loom/store/v1/`), the
`BlobStore` trait encapsulating loose FastCDC v2020 content-addressed chunks,
the unified logical SQLite catalog schema supporting RFC 0004's three-tier
durability model alongside independent checksummed per-snapshot `.meta` exports
and `loom catalog rebuild` for empty-database disaster recovery, the `flock`
concurrency protocol, and the `loom ingest`, `loom checkout`, `loom verify`, and
`loom catalog rebuild` contracts. Materialization emits ordinary, safely
mutable, independent files—using OS Copy-on-Write (CoW) reflinks directly for
single-chunk files (trusting write-time verification by default, with opt-in
`--verify`) and verified single-pass streaming assembly for multi-chunk files,
with target-volume fail-closed projection checks aligned with RFC 0001 and RFC
0004, no hardlinks, no `.loom-receipt` workspace sentinels, and no `loom detach`
command. Performance optimizations beyond this baseline—tiny-chunk SQLite
packing (`small_blobs`) and an optional bounded whole-file CoW accelerator—are
designed into the architecture's seams and gated behind explicit empirical
benchmarks.

## Motivation

Consider a developer juggling several versions of a 4 GiB cross-compiler SDK
and a 2 GiB incremental build directory. They want to snapshot a build before
a risky refactor, deduplicate unchanged binaries and headers across versions,
and materialize either the entire SDK or just `./bin` into another workspace
without running a privileged daemon or kernel filesystem driver.

Three physical realities break the naive design of a local content-addressed
artifact store:

1. **Multi-chunk CDC files cannot be reified via whole-file reflinks or
   hardlinks.** Content-defined chunking (FastCDC) cuts large files at
   content-derived byte boundaries so insertions and shifts resynchronize across
   versions. Those boundaries are not aligned to filesystem allocation blocks.
   macOS APFS `clonefile(2)` exposes no public sub-file extent-cloning API;
   Linux `FICLONERANGE` and Windows ReFS `FSCTL_DUPLICATE_EXTENTS_TO_FILE`
   require source and destination byte offsets to align modulo the filesystem's
   block or cluster size. Advancing both offsets by an unaligned prefix does not
   cure mismatched offsets, and rounding chunk cuts to block boundaries destroys
   FastCDC's insertion resynchronization. Consequently, a multi-chunk file stored
   as separate loose blobs cannot be assembled onto disk by reflinking or
   hardlinking chunks together.
2. **Hardlinking authoritative store objects into workspaces violates store
   integrity.** An earlier Loom exploration proposed falling back to read-only
   hardlinks (`0444`) on non-CoW filesystems such as ext4 and standard NTFS. In
   a rootless, single-user CLI, read-only mode bits do not protect a shared
   inode: any build script, editor, or user under the same UID can `chmod +w` a
   hardlinked file—or alter its extended attributes or ACLs—silently corrupting
   both `~/.loom/store` and every sibling checkout sharing that inode. Hardlinks
   also force invasive workspace machinery: `loom detach` to copy-up before
   editing, `.loom-receipt` sentinel files that pollute user directories, and
   path-based checkout leases that rot whenever a user moves or deletes a folder.
3. **Unsafe memory mapping and database-only metadata create silent failure
   modes.** Using `unsafe` `mmap` over live user directories during ingest
   exposes the process to uncatchable `SIGBUS` undefined behavior if another
   process truncates a file mid-read. Meanwhile, keeping canonical `Tree` and
   `ChunkMap` objects exclusively inside an embedded database turns database
   corruption or accidental deletion into permanent data loss for locally
   ingested snapshots that exist nowhere else.

Loom's local engine must therefore honor four constitutional principles from
the start: every default checkout is an independent, ordinary file tree
(`ax:independence-over-aliasing`), explicit durability boundaries separate
permanent Tier 1 pins from Tier 2 live lockfile references and Tier 3
budget-evictable caches (`ax:explicit-durability-boundaries`), canonical storage
is chunks with whole-file CoW acceleration strictly optional and bounded
(`ax:optional-acceleration`), and the baseline works daemonless and rootless
across Linux, macOS, and Windows by emitting real files
(`ax:portability-and-reality-first`).

This RFC owns `~/.loom/store/v1/`, `BlobStore`, FastCDC ingestion, the unified
logical SQLite catalog schema, the `flock` concurrency protocol, the
`snapshots/<id>.meta` disaster-recovery layer and `loom catalog rebuild`, the
`loom ingest`, `loom checkout`, and `loom verify` contracts, and the Stage 2/3
empirical benchmark gates. Canonical `Tree` and `ChunkMap` wire framing,
digest/identifier syntax, `<ref>[:<subpath>]` parsing, executable-bit
extraction, symlink rules, and storage validity belong to
[RFC 0001](0001-wire-format-and-merkle-identity.md); in-place directory
replacement (`loom sync`), host metadata boundaries, and
`journal/<op-uuid>.loom-journal` crash recovery (`loom recover`) belong to
[RFC 0003](0003-sync-and-crash-recovery.md); declarative `loom.toml` /
`loom.lock` recipes, declared `platforms` authoring checks, remote/archive
adapters, and three-tier retention policy (`loom pin`, `loom unpin`,
`loom status`, `loom cache`, `loom gc`) belong to
[RFC 0004](0004-declarative-recipes-and-retention.md).

## Guide-Level Explanation

### A Running Workflow

Suppose a developer maintains a cross-compiler toolchain in `./sdk` containing
roughly 12,000 small headers and scripts (`<= 128 KiB`) alongside a dozen large
compiler binaries and static libraries (`20 MiB`–`300 MiB` each).

First, they capture a permanently pinned local snapshot using `--name`:

```sh
loom ingest ./sdk --name sdk-1.0
```

Loom walks `./sdk` without following symlinks, chunks each regular file with
FastCDC v2020, stores unique chunks into `~/.loom/store/v1/chunks/`, builds the
canonical per-directory Merkle `Tree` and `ChunkMap` objects defined by RFC
0001, writes a checksummed per-snapshot recovery export to
`~/.loom/store/v1/snapshots/<id>.meta`, and commits the snapshot and its Tier 1
named pin (`sdk-1.0`) into `catalog.sqlite`. It prints honest, directly measured
telemetry:

```text
Snapshot:  snap_01JFK7W4Q2N8M4P6Q8R0S2T4V6 (pinned: sdk-1.0)
Tree:      blake3:9c4a...e102
Logical:   3.84 GiB (12,418 files: 14 empty, 12,391 single-chunk, 13 multi-chunk)
Stored:    3.84 GiB new chunks, 0 B reused
Elapsed:   1.9s
```

If the developer instead runs an unnamed `loom ingest ./sdk` during quick
experimentation, Loom still stores the snapshot cleanly, places it in Tier 3
(budget-evictable *after* remote-reconstructible caches), skips `.meta` export
until pinned, and prints a one-line hint showing how to `--name <tag>` or run
`loom pin <snapshot_id> [--name <tag>]` if they want to promote it to Tier 1.
Conversely, when a named pin is no longer needed, `loom unpin sdk-1.0` removes
its Tier 1 protection and `.meta` export so `loom gc` may reclaim unshared
chunks.

Next, they patch one compiler pass, rebuilding a `140 MiB` binary and updating
six headers, then snapshot again:

```sh
loom ingest ./sdk --name sdk-1.1
```

Because `Tree` objects are per-directory Merkle nodes and large binaries are
chunked with FastCDC, unchanged subdirectories deduplicate structurally,
unchanged small files deduplicate whole, and unchanged regions of the shifted
`140 MiB` binary reuse existing chunks in the store.

Later, they want only the compiler binaries in a CI scratch directory, and a
full copy of the SDK in a separate experimental workspace:

```sh
loom checkout sdk-1.1:/bin ./scratch/bin
loom checkout sdk-1.1 ./work/sdk
```

The first command is **subtree-native**: Loom resolves `sdk-1.1` (accepting
`sdk-1.1:/bin` and `sdk-1.1:bin` equivalently, plus explicit `pin:`, `lock:`,
`blake3:`, and `b3:` prefixes), walks only the root `Tree` and its `bin` child
`Tree`, and never reads untouched sibling trees such as `include/` or `share/`
(or any of their chunks). Because projection validation inspects only the
projected subtree against the actual target volume, a Windows or macOS developer
can check out a clean subtree such as `linux-sdk:/usr/bin` even if another
untouched directory in `linux-sdk` contains Linux-only filenames or case
collisions. The second command materializes the full tree into `./work/sdk`. The
exact same `loom checkout` command also resolves artifact names from the current
project's `loom.lock` (auto-fetching on store miss unless `--offline` is
supplied, and failing closed if an unprefixed name matches both an active pin
and a `loom.lock` artifact pointing to different trees).

### The Mental Model: Two Materialization Paths, One Independent Result

Once you accept that OS filesystems clone whole files cleanly but cannot stitch
arbitrary unaligned chunks together via reflinks, Loom's materialization model
falls into place cleanly:

```text
File entry in RFC 0001 Tree
  ├── size == 0                 ──► create empty file (+x if executable)
  ├── chunk_count == 1          ──► BlobStore::try_clone_into (CoW reflink)
  │     (all files <= 128 KiB,        ├── Cloned      ──► restore mode on independent target
  │      plus larger uncut files)     │                   (trust write-time verify; --verify re-hashes)
  │                                   └── Unsupported ──► verified streaming copy
  └── chunk_count > 1           ──► stream chunks directly into staged target
                                      (verify each chunk digest + whole-file digest;
                                       single write pass, never double-written)
```

- **Single-chunk files clone directly from the chunk store.** With Loom's
  starting FastCDC profile (`128 / 512 / 2048 KiB`), every file `<= 128 KiB`—and
  many larger files up to `2048 KiB` that contain no interior cut—is stored as a
  single chunk whose `chunk_digest` equals its `file_digest`. That loose chunk
  *is* the complete file. On APFS, Btrfs, XFS, and Windows ReFS, `loom checkout`
  clones it directly into the staged destination via `reflink-copy` and sets the
  executable bit on the newly independent target inode, trusting write-time
  `put_if_absent` verification plus read-only blob permissions by default (with
  opt-in `loom checkout --verify` and `loom verify` for full read-time hashing).
  On ext4, standard NTFS, or across volumes, `try_clone_into` returns
  `CloneOutcome::Unsupported` and Loom falls back transparently to a verified
  copy.
- **Multi-chunk files stream directly on cold miss.** Rather than maintaining a
  mandatory second store of assembled whole files (which causes 2x–3x disk
  amplification), Loom opens each chunk in order through `BlobStore::open_read`
  and streams it directly into the staged target file, checking every chunk
  digest and the full-file `file_digest` as bytes flow.
- **Every checked-out file is ordinary and independent.** Independent files
  (OS CoW clone where supported, verified streaming copy on ext4 and standard
  NTFS; no hardlinks) are the settled MAP default per
  `ax:independence-over-aliasing`. Neither `./scratch/bin` nor `./work/sdk`
  contains hardlinks into the store, `.loom-receipt` sentinel files, or
  registered checkout leases. A user can edit files in `./work/sdk`, run
  `chmod`, move the directory, or delete it with `rm -rf` without ever running
  `loom detach` or risking store corruption.

### Architectural Seams

Three boundaries keep the local engine clean and extensible:

1. **`BlobStore` hides physical chunk layout.** Higher layers never see paths
   inside `chunks/`. Today `BlobStore` stores loose files; if benchmarks justify
   it, a SQLite `small_blobs` tier for `< 4 KiB` chunks or a future packfile
   backend slots behind `BlobStore` without changing a single wire digest,
   catalog query, or remote key.
2. **SQLite is the fast index; `snapshots/<id>.meta` and `journal/` are the
   Tier 1 durability net.** `catalog.sqlite` stores immutable canonical RFC 0001
   `Tree` and `ChunkMap` bytes alongside rebuildable edge tables (`tree_edges`,
   `map_chunks`, `chunk_map_index`), unified `snapshots` and `snapshot_maps`,
   Tier 1 `pins` (including RFC 0003 sync reservations), Tier 2 weak `loom.lock`
   liveness pointers (`lockfile_roots`), and Tier 3 usage tracking (`usage`) for
   fast subtree lookup, reachability, cost/frequency-aware retention, and
   logical vs. unique/reclaimable byte accounting. Because every Tier 1 pinned
   snapshot and every in-flight RFC 0003 `loom sync` exports a checksummed
   `snapshots/<id>.meta` file (and live syncs maintain
   `journal/<op-uuid>.loom-journal`), deleting `catalog.sqlite` never destroys
   Tier 1 durable state: `loom catalog rebuild` reconstructs the catalog from
   disk.
3. **Optimizations are earned by measurements, not assumptions.** FastCDC sizing,
   tiny-chunk packing, and an optional bounded whole-file CoW accelerator each
   have explicit benchmark gates before activation.

## Reference-Level Explanation

### 1. Store Directory Layout (`~/.loom/store/v1/`)

The store root is resolved in precedence order:

1. Explicit CLI flag `--store <path>`
2. Environment variable `LOOM_STORE`
3. Platform default: `<home>/.loom/store/v1/`

The versioned `v1/` directory isolates future incompatible storage layouts.
Loom requires the store root to reside on a local filesystem supporting OS file
locking and SQLite WAL mode.

```text
~/.loom/store/v1/
├── chunks/
│   └── xx/
│       └── <64-char-lowercase-hex-blake3>   # Loose content-addressed chunk blobs
├── snapshots/
│   └── <snapshot-id>.meta                   # Independent checksummed snapshot rebuild exports
├── catalog.sqlite                           # Bundled SQLite catalog (+ -wal / -shm sidecars)
├── journal/                                 # Reserved for RFC 0003 sync/mutation recovery journals
├── tmp/                                     # Same-volume temporary staging for atomic writes
└── lock                                     # OS flock lockfile (shared readers / exclusive mutators)
```

- **`chunks/xx/<blake3>`:** Sharded by the first byte (2 lowercase hex
  characters) of the chunk's 32-byte BLAKE3 digest to bound per-directory entry
  counts. Loose chunk files are created read-only (`0444` on Unix) as
  defense-in-depth against accidental external edits, though correctness never
  depends on sharing them via hardlinks.
- **`snapshots/<id>.meta`:** Checksummed per-snapshot metadata exports written
  atomically via `tmp/` for every Tier 1 pinned snapshot (including `--name
  <tag>` commits and explicit `loom pin` calls) and before committing
  destructive in-flight operations (such as RFC 0003 `loom sync` swaps). Each
  `.meta` file captures the snapshot's canonical `Tree` + `ChunkMap` closure,
  `snapshot_maps`, and full Tier 1 pin set (`{name, state, op_uuid}`).
- **`tmp/`:** Resides inside the store root so temp-to-final renames stay on the
  same volume (avoiding `EXDEV`). Orphaned temp files from crashed processes are
  safe to clean under the exclusive store lock.
- **`journal/`:** Reserved for RFC 0003's `journal/<op-uuid>.loom-journal`
  crash-recovery journals; RFC 0002 initializes the directory, inspects it
  non-mutatingly under `LOCK_SH` at read-command startup, replays live journals
  during `loom catalog rebuild`, and never deletes active journal entries.

### 2. `BlobStore` Trait Abstraction

All chunk byte storage and OS CoW cloning passes through `BlobStore`. No caller
above `BlobStore` may construct, inspect, or assume filesystem paths under
`chunks/`.

```rust
pub type Digest = [u8; 32];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutOutcome {
    Inserted,
    AlreadyPresent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloneOutcome {
    Cloned,
    Unsupported,
}

#[derive(Debug, thiserror::Error)]
pub enum BlobError {
    #[error("chunk not found: {0}")]
    NotFound(String),
    #[error("chunk digest mismatch: expected {expected}, got {actual}")]
    DigestMismatch { expected: String, actual: String },
    #[error("blob store I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub trait BlobStore: Send + Sync {
    /// Stream bytes into the store, verifying `BLAKE3(bytes) == expected`.
    /// Must be atomic: readers never observe partial or corrupt blobs.
    fn put_if_absent(
        &self,
        expected: Digest,
        reader: &mut dyn std::io::Read,
    ) -> Result<PutOutcome, BlobError>;

    /// Open a bounded streaming reader over the chunk bytes.
    /// Returns `BlobError::NotFound` if absent.
    fn open_read(&self, digest: Digest) -> Result<Box<dyn std::io::Read + Send>, BlobError>;

    /// Fast existence check for deduplication during ingest.
    fn contains(&self, digest: Digest) -> Result<bool, BlobError>;

    /// Delete a chunk. Must only be invoked by GC under the exclusive store lock.
    /// Returns `Ok(true)` if removed, `Ok(false)` if already absent.
    fn delete(&self, digest: Digest) -> Result<bool, BlobError>;

    /// Attempt an OS CoW reflink of `digest` into `dest_path`, which must not yet exist.
    /// Unsupported CoW (wrong filesystem, cross-volume) returns `Ok(CloneOutcome::Unsupported)`
    /// and leaves no file at `dest_path`. I/O errors and missing chunks fail hard.
    fn try_clone_into(
        &self,
        digest: Digest,
        dest_path: &std::path::Path,
    ) -> Result<CloneOutcome, BlobError>;
}
```

#### Loose-Chunk Implementation Invariants (`LooseBlobStore`)

- **Verified atomic `put_if_absent`:**
  1. Fast-path check: if `chunks/xx/<hex>` already exists, return
     `Ok(PutOutcome::AlreadyPresent)` without rewriting.
  2. Create a unique temporary file in `tmp/` (`tempfile` crate).
  3. Stream bytes from `reader` in bounded chunks (e.g., `64 KiB` buffer) while
     updating a `blake3::Hasher`.
  4. Verify `hasher.finalize() == expected`. On mismatch, delete the temp file
     and return `Err(BlobError::DigestMismatch { .. })`.
  5. Call `file.sync_all()`, set read-only permissions (`0444` on Unix), and
     atomically rename into `chunks/xx/<hex>` (creating shard directory `xx/` on
     demand). If a concurrent writer won the race on a non-overwrite rename,
     discard the temp file and return `Ok(PutOutcome::AlreadyPresent)`.
  6. Fsync the parent shard directory `chunks/xx/` on new insertion so the
     directory entry survives crashes before catalog commit.
- **Bounded streaming `open_read`:** Opens `chunks/xx/<hex>` as a buffered
  streaming reader without `mmap` or unbounded heap allocation. Callers verify
  the chunk digest as bytes are consumed (or wrap with a verifying reader that
  returns `BlobError::DigestMismatch` on EOF mismatch).
- **Windows read-only cleanup in `delete`:** Because loose chunk blobs are
  stored read-only as defense-in-depth, `LooseBlobStore::delete` MUST
  explicitly clear `FILE_ATTRIBUTE_READONLY` on Windows before unlinking a blob
  so GC sweeps never fail with `ERROR_ACCESS_DENIED`.
- **CoW cloning via `try_clone_into`:** Calls `reflink_copy::reflink`
  directly (not `reflink_or_copy`, so Loom retains control over fallback
  verification and telemetry).
  - **Normal unsupported outcomes (`Ok(CloneOutcome::Unsupported)`):**
    Cross-device links (`EXDEV`), filesystem lack of CoW support (`ENOTSUP`,
    `EOPNOTSUPP`, `ENOSYS`, and `EINVAL` when the destination volume does not
    support cloning), and Windows equivalents (`ERROR_NOT_SUPPORTED`,
    `ERROR_INVALID_FUNCTION`, `ERROR_NOT_SAME_DEVICE`). Before returning
    `Unsupported`, `LooseBlobStore` guarantees no partial file remains at
    `dest_path`.
  - **Hard failures (`Err(..)`):** Missing source chunk (`BlobError::NotFound`),
    `ENOSPC`, `EIO`, permission errors (`EACCES`/`EPERM`), or destination
    already existing (`EEXIST`). These never silently fall back to copying.
  - Because a future `small_blobs` or packfile backend cannot CoW-clone a
    sub-file slice, those backends simply return `Ok(CloneOutcome::Unsupported)`
    for packed blobs and let the caller run the verified streaming copy path.

### 3. FastCDC v2020 Chunking Profile and Safe File Reading

#### Starting Profile (`profile_id = 1`)

Loom's starting baseline profile (registered under RFC 0001's `profile_id`
mechanism) uses `fastcdc` (v2020 normalized chunking):

| Parameter | Value | Notes |
| --- | --- | --- |
| Algorithm | FastCDC v2020 | Normalized chunking (`fastcdc::v2020`) |
| `min_size` | `128 KiB` (`131,072` B) | Single-chunk fast-path threshold |
| `avg_size` | `512 KiB` (`524,288` B) | Target average chunk size |
| `max_size` | `2048 KiB` (`2,097,152` B) | Upper bound on chunk size |
| `normalization` | `1` (`Normalization::Level1`) | Balanced cut-point distribution |
| `seed` | `0` | Fixed deterministic seed |
| State reset | Per file | Independent of directory walk order |

The Gear table and boundary behavior for `profile_id = 1` MUST be pinned by
checked-in golden boundary test vectors so crate updates cannot silently drift
chunk cuts for an existing `profile_id`.

#### Three-Tier File Read Path (No `unsafe mmap`)

Loom MUST NOT use `unsafe` `mmap` when reading live user files during
`loom ingest` (or `loom sync`). Concurrent truncation of a memory-mapped file by
another process delivers `SIGBUS`, which is undefined behavior in Rust and
cannot be caught cleanly. Instead, Loom uses bounded streaming I/O combined with
`blake3` SIMD hashing and `rayon` file-level parallelism:

1. **Empty files (`size == 0`):**
   - `file_digest = BLAKE3(b"")` (`blake3:af1349b9...`).
   - Empty files have `0` chunks and are **explicitly exempt** from requiring a
     `ChunkMap` object in `objects` or a row in `snapshot_maps` (while RFC 0001
     still defines the canonical 54-byte empty `ChunkMap` for wire completeness).
   - No blob is written to `BlobStore`.
2. **Small-file single-chunk fast path (`1 <= size <= 128 KiB`):**
   - Bypass `fastcdc::v2020::StreamCDC`, whose internal ring buffer allocates
     `2 MiB` per stream.
   - Read the file directly into a bounded buffer (at most `128 KiB + 1` bytes);
     if the observed byte count disagrees with the initial stat size or exceeds
     `128 KiB`, fail closed on concurrent mutation so snapshots remain
     self-consistent.
   - Compute `digest = BLAKE3(bytes)` once, reuse `digest` as both
     `chunk_digest` and `file_digest`, call `BlobStore::put_if_absent`, and emit
     a 1-entry `ChunkMap`.
3. **Streaming FastCDC path (`size > 128 KiB`):**
   - Stream through `StreamCDC` using bounded reads while maintaining a running
     whole-file `blake3::Hasher` alongside per-chunk `BLAKE3` hashing in one
     pass.
   - Verify the sum of chunk lengths equals the total bytes read and the final
     whole-file digest matches `File.file_digest`.
   - If a file in `(128 KiB, 2048 KiB]` produces exactly one chunk (no interior
     cut point before EOF), its single `chunk_digest` still equals `file_digest`
     and it automatically qualifies for the single-chunk CoW checkout fast path.

### 4. Bundled SQLite Catalog, Concurrency Protocol, and `.meta` Recovery

#### Engine Configuration

The catalog uses `rusqlite` compiled with the `bundled` feature so Loom never
depends on host `libsqlite3` versions or compile flags. On every writable
connection open, Loom executes:

- `PRAGMA journal_mode = WAL;`
- `PRAGMA synchronous = FULL;`
- `PRAGMA foreign_keys = ON;`
- On macOS: `PRAGMA fullfsync = ON;` (providing the barrier durability relied on
  by RFC 0003's crash-recoverable swaps).

Busy-wait timeouts are scoped by write durability class (normal wait for durable
catalog mutations vs. a short `50 ms` timeout for best-effort `usage` telemetry;
see below). When `~/.loom/store/v1/` is mounted or opened read-only, Loom opens
`catalog.sqlite` with SQLite's `?immutable=1` URI parameter so read commands
(`loom checkout --offline`, `loom status`, `loom cache`, `loom verify`) operate
cleanly without attempting WAL/SHM creation or metadata writes.

Schema migrations are tracked via `PRAGMA user_version`. Opening a store whose
`user_version` is newer than the running binary fails closed with an actionable
diagnostic rather than silently misinterpreting rows.

#### Concurrency Protocol (`flock`, Safe Lock Transitions, and Write Ordering)

Because the filesystem (`chunks/`, `snapshots/*.meta`, `journal/`) and
`catalog.sqlite` are separate persistence layers, Loom coordinates store-wide
concurrency using OS file locks (`fs4`) on `~/.loom/store/v1/lock`:

| Operation Class | `lock` Mode | Hold Duration & Startup Check | SQLite Transaction Discipline |
| --- | --- | --- | --- |
| Readers (`checkout` on local hit, `fetch` on local hit, `status`, `cache`, `verify`) | **`LOCK_SH`** | Acquire `LOCK_SH` first and inspect `journal/` non-mutatingly; only if a pending `.loom-journal` exists do they transition to `LOCK_EX` for RFC 0003 recovery before re-acquiring `LOCK_SH`. Held through materialization & publish. | Short read transactions to fetch needed `Tree` / `ChunkMap` rows; release before streaming I/O; durable `lockfile_roots` upsert only on insert/change; separate `50 ms` advisory `usage` update after read completes. |
| Mutators (`ingest`, `sync`, `pin`, `unpin`, `fetch` on miss, `gc`, `catalog rebuild`, `recover`, cold `checkout` auto-fetch phase) | **`LOCK_EX`** | Held across store mutation, `.meta`/journal export, catalog commit, and any opportunistic auto-GC (RFC 0004 reuses the mutator's already-held `LOCK_EX`). Cold `checkout` releases `LOCK_EX` and acquires `LOCK_SH` before streaming materialization. | Single atomic SQLite commit transaction *after* all blobs, required `.meta` files, and (for `loom sync`) `journal/*.loom-journal` files are fsynced on disk. |

Four load-bearing concurrency and crash-consistency invariants govern this
protocol:

1. **Parallel readers, read-only stores, and GC safety:** Multiple concurrent
   checkouts proceed in parallel under `LOCK_SH`, and inspecting `journal/`
   under `LOCK_SH` first keeps read-only (`?immutable=1`) stores functional when
   no recovery is pending. GC and mutators hold `LOCK_EX`, so GC can never
   unlink a chunk being read by an active checkout or sweep uncommitted ingest
   chunks.
2. **Safe lock transitions (never upgrade in place):** Loom MUST NEVER attempt
   an in-place `LOCK_SH -> LOCK_EX` upgrade (which deadlocks on BSD/macOS and
   Windows). Whenever a command must escalate from shared to exclusive (pending
   `.loom-journal` startup recovery or cold `checkout` auto-fetch), it releases
   `LOCK_SH`, acquires `LOCK_EX`, and **re-checks catalog and `journal/` state**
   before mutating. Conversely, whenever a command downgrades `LOCK_EX ->
   LOCK_SH` (such as a cold `checkout` moving from auto-fetch to
   materialization), it releases `LOCK_EX`, acquires `LOCK_SH`, and
   **re-verifies that the resolved snapshot rows still exist** before streaming
   files.
3. **Strict one-way crash-safe write order:** Every store mutation MUST persist
   layers in this exact order:
   1. Write, verify, and fsync chunks via `BlobStore::put_if_absent` (including
      parent shard directory fsync).
   2. Write and fsync `snapshots/<snapshot_id>.meta` (whenever creating or
      updating a Tier 1 pinned snapshot or an in-flight RFC 0003 `loom sync`
      snapshot).
   3. For RFC 0003 `loom sync`, write and fsync
      `journal/<op-uuid>.loom-journal` (`phase = "preparing"`) *before* DB
      commit so a crash after commit can never strand an orphaned `'reserved'`
      pin without a live journal.
   4. Commit `catalog.sqlite` **last**.

   A crash before SQLite commit may leave unreferenced orphan chunks in
   `chunks/` or temp files in `tmp/`—reclaimed later by `loom gc`—but can never
   leave a committed catalog snapshot pointing to missing chunks.
4. **Durable `lockfile_roots` upsert vs. advisory `usage` telemetry:**
   - **Durable `lockfile_roots` upsert:** Whenever `loom lock`, `loom fetch`, or
     `loom checkout` resolves an artifact through a project `loom.lock`, Loom
     upserts `(lockfile_path, artifact_name) -> snapshot_id` *only* when
     inserting a new row or changing its referenced `snapshot_id`/`tree_digest`
     (using a normal SQLite busy timeout on writable stores—**never silently
     dropping Tier 2 registration on `SQLITE_BUSY`**). On read-only stores
     (`?immutable=1`), `lockfile_roots` writes are skipped cleanly without
     error.
   - **Best-effort advisory `usage` updates:** Recency and frequency bumps in
     `usage` (consumed by RFC 0004's Tier 3 GDSF eviction) are batched after a
     checkout completes under a short `50 ms` busy timeout. If `SQLITE_BUSY`
     fires under contention—or if the store is opened read-only—Loom logs a
     debug warning (or skips) and still succeeds rather than failing a completed
     read.

#### Unified Logical Catalog Schema

Per `ax:explicit-durability-boundaries`, the catalog supports Loom's three-tier
durability model—Tier 1 explicit pins and active RFC 0003 journals (never
auto-evicted), Tier 2 live `loom.lock` references (`lockfile_roots`), and Tier 3
cost/frequency-evictable caches—whose retention policy and `loom gc` /
`loom status` / `loom cache` behavior are owned by
[RFC 0004](0004-declarative-recipes-and-retention.md).

RFC 0002 owns the single unified **logical** catalog schema shared by all four
RFCs (physical SQLite storage tuning such as `WITHOUT ROWID` and secondary
covering indexes is finalized during Stage 2 implementation). Authoritative
canonical RFC 0001 bytes live in `objects`; edge and lookup tables are purely
rebuildable indexes:

- **`objects(kind, digest, bytes)`** — Primary key `(kind, digest)` with
  `kind IN (1, 2)` (`1 = Tree`, `2 = ChunkMap`) and 32-byte `digest`, enforcing
  `BLAKE3(bytes) == digest`. **Composite foreign-key invariant:** every foreign
  key in the catalog that references `objects` MUST reference the composite key
  `(kind, digest)` with `kind = 1` (for `Tree` digests) or `kind = 2` (for
  `ChunkMap` digests)—never a single-column `digest` reference.
- **`tree_edges(parent_tree, entry_name, child_kind, child_digest)`** —
  Rebuildable index derived from `Tree` objects (`kind = 1`). Primary key
  `(parent_tree, entry_name)`; composite FK `(1, parent_tree) -> objects(kind,
  digest)`; `child_kind IN (1, 2, 3)` (`1 = Dir`, `2 = File`, `3 = Symlink`,
  with `child_digest` nullable for `Symlink`).
- **`map_chunks(map_digest, seq, chunk_digest, length)`** — Rebuildable index
  derived from `ChunkMap` objects (`kind = 2`). Primary key `(map_digest, seq)`;
  composite FK `(2, map_digest) -> objects(kind, digest)`; `length > 0`.
- **`chunk_map_index(file_digest, profile_id, map_digest)`** — Rebuildable
  lookup mapping `(file_digest, profile_id) -> map_digest`. Primary key
  `(file_digest, profile_id)`; composite FK `(2, map_digest) -> objects(kind,
  digest)`. **Maintenance invariant:** both `loom gc` (RFC 0004) and
  `loom catalog rebuild` MUST maintain and sweep `chunk_map_index`.
- **`snapshots(snapshot_id, root_tree_digest, origin, created_at, logical_bytes, recipe_digest, source_summary)`** —
  Single unified table for **all** committed snapshots across local ingests,
  local syncs, and RFC 0004 remote recipes (eliminating any parallel
  `recipe_cache` split). Primary key `snapshot_id`
  (`snap_<26-char-UPPERCASE-ULID>`); composite FK `(1, root_tree_digest) ->
  objects(kind, digest)`; `origin IN ('local_ingest', 'local_sync',
  'remote_recipe')`; `logical_bytes >= 0`; nullable 32-byte `recipe_digest`
  (populated for `remote_recipe` snapshots, `NULL` for local snapshots);
  nullable `source_summary`.
- **`snapshot_maps(snapshot_id, file_digest, map_digest)`** — Exact 1-to-1
  `ChunkMap` selection for every **non-empty** file (`size > 0`) referenced by a
  snapshot (local or remote). Primary key `(snapshot_id, file_digest)`; FK
  `snapshot_id -> snapshots(snapshot_id)` (`ON DELETE CASCADE`); composite FK
  `(2, map_digest) -> objects(kind, digest)`. **Empty-file exemption:** files
  with `size == 0` have `0` chunks and MUST NOT require a `ChunkMap` object or
  `snapshot_maps` row.
- **`pins(pin_id, snapshot_id, name, state, op_uuid, pinned_at)`** — Unified
  Tier 1 explicit pins and RFC 0003 `loom sync` tag reservations (no separate
  `tags` table). Primary key `pin_id`; FK `snapshot_id ->
  snapshots(snapshot_id)` (`ON DELETE CASCADE`); `name` is `UNIQUE` and nullable
  (`NULL` for unnamed Tier 1 pins; when present, conforms to RFC 0001 identifier
  rules); `state IN ('reserved', 'active')`; nullable `op_uuid` (linking
  `'reserved'` rows to RFC 0003 `journal/<op-uuid>.loom-journal`); `pinned_at`.
  **Visibility and protection invariant:** all user-facing read and lookup paths
  filter `state = 'active'`, whereas `name` uniqueness and Tier 1 GC
  reachability protect **both** `'reserved'` and `'active'` rows.
- **`lockfile_roots(lockfile_path, artifact_name, snapshot_id, tree_digest, recipe_digest, last_seen_at)`** —
  Tier 2 weak liveness pointers checked on disk during RFC 0004 `loom gc`.
  Primary key `(lockfile_path, artifact_name)`; FK `snapshot_id ->
  snapshots(snapshot_id)`; composite FK `(1, tree_digest) -> objects(kind,
  digest)`; `recipe_digest`. Referencing `snapshot_id` explicitly ensures every
  Tier 2 lockfile root unambiguously inherits its `snapshot_maps`.
- **`usage(snapshot_id, last_used_at, use_count, decayed_freq, acquisition_cost)`** —
  Tier 3 access recency, decayed frequency, and acquisition-cost metadata
  consumed by RFC 0004's GDSF eviction across both remote recipe snapshots and
  unnamed local snapshots. Primary key `snapshot_id` with FK `snapshot_id ->
  snapshots(snapshot_id)` (`ON DELETE CASCADE`).

**Pinning invariant (`snapshot_maps`):** RFC 0001 decouples `Tree` identity
(`file_digest`) from `ChunkMap` (`profile_id` and chunk list). Because multiple
`ChunkMap` objects may exist for the same `file_digest` under different profiles,
every committed snapshot explicitly pins the exact `map_digest` for each
non-empty file in `snapshot_maps` (empty files `size == 0` are exempt). Both
`loom checkout` and RFC 0004's `loom gc` walk `snapshot -> root_tree_digest ->
Tree -> File -> snapshot_maps.map_digest -> map_chunks.chunk_digest`,
guaranteeing unambiguous reconstruction, GC reachability, and directly measured
logical vs. unique/reclaimable byte accounting in `loom status` and
`loom cache`.

#### Independent `snapshots/<id>.meta` Exports, Multi-Pin `unpin`, and `loom catalog rebuild`

Because `chunks/xx/<blake3>` holds only raw file chunks—not `Tree` or `ChunkMap`
metadata—wiping or corrupting `catalog.sqlite` would strand Tier 1 pinned
snapshots unless their metadata closure also exists independently on disk.

Every Tier 1 pinned snapshot—whether created via `loom ingest --name <tag>`,
`loom sync --name <tag>`, or promoted via `loom pin <ref> [--name <tag>]`—as
well as every RFC 0003 `loom sync` snapshot *before* touching the user's
directory, writes `~/.loom/store/v1/snapshots/<id>.meta` atomically (`tmp/` ->
`sync_all()` -> atomic rename -> parent dir fsync). Unpinned Tier 3 snapshots
do not export `.meta` files while unpinned; promoting one via `loom pin` writes
(or atomically rewrites) `.meta` before committing the `pins` row. Each `.meta`
file is a versioned, self-contained, BLAKE3-checksummed record containing:

- Format header + version + monotonic per-snapshot generation + `snapshot_id`,
  `created_at`, `origin`, `logical_bytes`, optional `recipe_digest`,
  `source_summary`, and `root_tree_digest`;
- The snapshot's **full Tier 1 pin set**: every `{name, state, op_uuid}` binding
  currently attached to `snapshot_id` (covering unnamed pins with `name = null`,
  named `'active'` pins, and `'reserved'` RFC 0003 sync reservations);
- The snapshot's exact pinned `(file_digest -> map_digest)` `snapshot_maps`
  entries (for non-empty files);
- The complete deduplicated closure of canonical RFC 0001 `Tree` and `ChunkMap`
  framed byte objects reachable from `root_tree_digest`;
- A trailing 32-byte `BLAKE3` checksum covering all preceding bytes.

**Multi-pin `loom unpin` durability:** Removing a Tier 1 pin via
`loom unpin <name|id>` follows two distinct cases under `LOCK_EX`:

1. **Other pins remain on `snapshot_id`:** Atomically rewrite
   `snapshots/<id>.meta` (`tmp/` -> `sync_all()` -> rename -> dir fsync) with
   the reduced pin set *before* committing the SQLite `pins` deletion so
   unpinned tags never resurrect on `loom catalog rebuild`.
2. **Zero pins remain on `snapshot_id`:** Delete the SQLite `pins` row(s)
   **first**, then unlink `snapshots/<id>.meta` **second**. An interrupted
   `loom unpin` is therefore conservative rather than losing a still-pinned Tier
   1 snapshot.

**Leftover `.meta` reconciliation (GC boundary):** During `loom gc` (RFC 0004,
under `LOCK_EX`), any `snapshots/<id>.meta` on disk whose `snapshot_id`
**exists in `catalog.sqlite` with zero `'active'` or `'reserved'` pins** AND no
live `journal/*.loom-journal` referencing it is a recognizable leftover from an
interrupted last-pin `loom unpin` (or unnamed `loom sync` cleanup): `loom gc`
verifies its checksum and safely unlinks the stale `.meta`. Conversely, any
`snapshots/<id>.meta` whose `snapshot_id` is **completely absent from
`catalog.sqlite`** (indicating database loss or an interrupted pre-commit
ingest/sync) **fails `loom gc` closed** and directs the user to run
`loom catalog rebuild`.

**Disaster recovery (`loom catalog rebuild`):** If `catalog.sqlite` is missing
or fails SQLite integrity checks, `loom catalog rebuild` (under `LOCK_EX`)
creates a fresh database, iterates every `snapshots/*.meta` file, verifies its
trailing BLAKE3 checksum, validates every embedded `Tree` and `ChunkMap` digest
against its canonical RFC 0001 bytes, checks that every referenced chunk exists
in `BlobStore`, and repopulates **`objects`, `tree_edges`, `map_chunks`,
`chunk_map_index`, `snapshots`, `snapshot_maps`, and `pins`**. It **also
replays any live `journal/*.loom-journal` files** (per RFC 0003) so State 4
`'reserved'` pins and in-flight `loom sync` operations survive a catalog wipe
intact. Unpinned Tier 2/Tier 3 recipe caches are deliberately omitted from
`.meta` exports because they can be re-derived from project `loom.toml` /
`loom.lock` files on demand. Recovery command roles stay crisp:
`loom catalog rebuild` repairs a missing or corrupt `catalog.sqlite`, whereas
`loom recover` (RFC 0003) resolves interrupted `journal/*.loom-journal` swap
states.

### 5. CLI Contracts: `loom ingest`, `loom checkout`, `loom verify`, and `loom catalog rebuild`

*(Three-tier retention UX and full `loom pin` / `loom unpin` / `loom status` /
`loom cache` / `loom gc` CLI contracts are owned by
[RFC 0004](0004-declarative-recipes-and-retention.md); RFC 0002 specifies the
store-level `pins` and `.meta` mutation invariants in §4 above.)*

#### `loom ingest <source> [--name <tag>]`

Ingests a local directory tree `<source>` into `~/.loom/store/v1/`.

1. **Preconditions & traversal:**
   - Acquire `LOCK_EX` on `lock`.
   - If `--name <tag>` is supplied, validate `<tag>` against
     [RFC 0001](0001-wire-format-and-merkle-identity.md)'s unified identifier
     rules (`^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`, forbidding 64-char hex strings,
     reserved prefixes `blake3`, `b3`, `pin`, `lock`, and `snap_`).
   - Verify `<source>` is an existing local directory outside `~/.loom/store`.
   - Traverse without following symlinks (`lstat`). Extract the executable bit
     on Unix via RFC 0001's uniform `(mode & 0o100) != 0` rule.
   - Fail closed on unsupported filesystem entries (FIFOs, Unix sockets, block
     or character devices) and names that violate RFC 0001's storage-validity
     rules.
   - Validate symlinks under RFC 0001's wire and containment rules: store
     relative POSIX `/` targets, resolve intermediate symlink components *within
     the ingested tree* (bounded hop limit, e.g., 40, with cycle detection), and
     fail closed on symlink cycles or any resolved path escaping `<source>`.
2. **Parallel chunking & blob publication:**
   - Process regular files in parallel (`rayon`) using the three-tier bounded
     streaming path (no `unsafe mmap`).
   - Publish chunks via `BlobStore::put_if_absent`.
   - Fail closed if a file's readable byte length disagrees with its stat size
     or errors mid-read (indicating concurrent mutation or I/O failure).
3. **Merkle tree & tiered commit:**
   - Build per-directory RFC 0001 `Tree` objects bottom-up (entries strictly
     sorted by raw UTF-8 name bytes) and `ChunkMap` objects for all non-empty
     files (empty files `size == 0` are exempt from `ChunkMap` and
     `snapshot_maps` rows).
   - Generate a unique `snapshot_id` (`snap_<26-char-UPPERCASE-ULID>`).
   - **If `--name <tag>` is supplied (Tier 1 named pin):** Write and fsync
     `snapshots/<snapshot_id>.meta` (containing the full pin set `[{name: <tag>,
     state: 'active', op_uuid: null}]`), then commit `objects`, `tree_edges`,
     `map_chunks`, `chunk_map_index`, `snapshots` (`origin = 'local_ingest'`,
     `logical_bytes`, `recipe_digest = NULL`), `snapshot_maps`, and `pins`
     (`name = <tag>`, `state = 'active'`) in one SQLite transaction.
   - **If `--name` is omitted (Tier 3 unpinned snapshot):** Commit `objects`,
     `tree_edges`, `map_chunks`, `chunk_map_index`, `snapshots` (`origin =
     'local_ingest'`, `logical_bytes`, `recipe_digest = NULL`), and
     `snapshot_maps` in one SQLite transaction without creating a `pins` row or
     `.meta` file.
   - Opportunistic auto-GC (RFC 0004) may run before releasing `LOCK_EX`,
     reusing the already-held lock.
4. **Telemetry & hint:** Print `snapshot_id` (`snap_<UPPERCASE-ULID>`), optional
   pin name, canonical `blake3:<64-hex>` root tree digest, logical bytes, newly
   stored vs. deduplicated chunk bytes, file breakdown (empty / single-chunk /
   multi-chunk), and elapsed time. For unnamed ingests, print a concise one-line
   hint showing how to pass `--name <tag>` or run
   `loom pin <snapshot_id> [--name <tag>]` if the user wants the snapshot kept
   permanently.

#### `loom checkout [--manifest <path>] [--offline] [--frozen] [--verify] <ref>[:<subpath>] <target>`

Materializes a full snapshot, directory subtree, or single regular file into
`<target>` as ordinary, independent files.

1. **Startup check & prefix-aware reference resolution:**
   - Acquire `LOCK_SH` on `lock` and inspect `journal/` non-mutatingly. Only if
     a pending `.loom-journal` exists does checkout release `LOCK_SH`, acquire
     `LOCK_EX`, run RFC 0003 startup recovery, and re-acquire `LOCK_SH`.
   - Parse `<ref>[:<subpath>]` using
     [RFC 0001](0001-wire-format-and-merkle-identity.md)'s prefix-aware parser:
     if the input starts with `blake3:`, `b3:`, `pin:`, or `lock:`, consume that
     explicit prefix plus the identifier or digest up to the **next** `:` (if
     any), with everything after that second `:` as `<subpath>`; otherwise split
     on the **first** `:`. Accept `<ref>:/subpath` and `<ref>:subpath`
     equivalently, stripping a single optional leading `/` and rejecting empty
     subpaths (`ref:`), `.`, `..`, `\`, NUL, and `//`.
   - Resolve `<ref>` cleanly without silent shadowing:
     - `pin:<name>`: resolve strictly against active Tier 1 pins (`pins.state =
       'active'`).
     - `lock:<name>`: resolve strictly against the project `loom.lock` (located
       via `--manifest <path>` if provided, else the current project).
     - `blake3:<hex>` / `b3:<hex>`: resolve strictly by canonical `Tree` digest
       (full 64-hex or unambiguous prefix `>= 8` hex chars).
     - **Unprefixed `<ref>`:** If `--manifest <path>` is passed, bare artifact
       names scope to that lockfile. Otherwise, resolve against active Tier 1
       pins (`pins.state = 'active'`), `snapshot_id` (`snap_...`), unambiguous
       `Tree` digests (64-hex or unambiguous `>= 8` hex prefix), and the current
       project's `loom.lock`. **Fail closed on ambiguity:** if an unprefixed
       `<ref>` matches **both** an active Tier 1 pin AND an artifact in
       `loom.lock` resolving to different `tree_digest`s, `loom checkout` MUST
       fail closed with an actionable `miette` diagnostic directing the user to
       pass `pin:<name>`, `lock:<name>`, or `--manifest <path>`. Never silently
       shadow.
     - **Lockfile resolution (`loom.lock` per RFC 0004):** Honor `--frozen`
       (refuse if `loom.lock` is missing or drifted from `loom.toml`). If the
       locked `tree_digest` is already present in `~/.loom/store/v1/`, perform
       a durable `lockfile_roots` upsert if inserting or changing the pointer
       (skipped cleanly on read-only `?immutable=1` stores) and proceed under
       `LOCK_SH`. If missing locally and `--offline` is set, fail closed without
       network access; otherwise release `LOCK_SH`, acquire `LOCK_EX`, re-check
       store state, auto-fetch via RFC 0004 (committing chunks, unified
       `snapshots`/`snapshot_maps`, and durable `lockfile_roots`), then release
       `LOCK_EX`, acquire `LOCK_SH`, and re-verify the resolved snapshot rows
       before materialization.
   - Load `snapshot_maps` from the resolved `snapshot_id` (including Tier 2
     `lockfile_roots.snapshot_id`); for raw `tree_digest` checkouts, select
     verified `ChunkMap` rows for non-empty files from a matching snapshot's
     `snapshot_maps` or `chunk_map_index`, failing closed if any non-empty file
     lacks a verified map.
   - **Subtree-native traversal & bare-symlink rejection:** Walk only the `Tree`
     objects along `:<subpath>`; untouched sibling `Tree` objects and their
     chunks are never read. If `<ref>[:<subpath>]` resolves directly to a
     `Symlink` entry, **fail closed** (a bare single symlink has no enclosing
     checkout root to enforce containment).
2. **Target preconditions & staging:**
   - **Directory checkout:** Fail closed if `<target>` already exists and is
     non-empty, is a non-directory, or is a filesystem mount point (Loom MUST
     NEVER remove a mount point).
   - **Single-`File` checkout:** Supported only when `<target>` does not already
     exist—in particular, **refuse if `<target>` is a pre-existing directory**
     (empty-directory replacement applies strictly to directory checkouts, never
     replacing a directory with a file).
   - Stage on the same volume as `<target>` to guarantee atomic publish without
     `EXDEV`. When populating a pre-existing empty directory on a filesystem
     supporting per-directory case sensitivity (such as NTFS
     `FILE_CS_FLAG_CASE_SENSITIVE_DIR`), stage inside `<target>` or preserve and
     reapply `<target>`'s per-directory case-sensitivity flag rather than
     unlinking `<target>` and destroying that flag.
3. **Pre-flight Target-Volume Projection Checks:**
   Cross-platform compatibility splits across three layers: universal UTF-8
   storage validity ([RFC 0001](0001-wire-format-and-merkle-identity.md)),
   declared `platforms` authoring checks at `loom lock` time
   ([RFC 0004](0004-declarative-recipes-and-retention.md)), and RFC 0002's
   target-volume projection checks below. Before creating any entry in staging,
   `loom checkout` validates the **projected subtree closure** in memory against
   the **actual target staging directory and volume**, failing closed before
   touching `<target>` on any violation:
   - **Universal wire, map, & symlink-chain containment invariants:** Reject
     invalid RFC 0001 entry names or tags, missing `ChunkMap` rows for non-empty
     files (`size > 0`), zero-length chunks, or `ChunkMap` length sums that
     disagree with `File.size`. Resolve every symlink's intermediate components
     *within the projected `Tree`* (bounded hop limit, e.g., 40, with cycle
     detection), failing closed on symlink cycles or any resolved path escaping
     above the projected checkout root. All staging file and directory creation
     enforces `O_NOFOLLOW` / non-following traversal.
   - **Direct target staging-directory probing (case & Unicode normalization):**
     Whenever the projected subtree contains potential case or Unicode `NFC` /
     `NFD` sibling collisions, probe the actual destination staging directory
     directly—accounting for APFS normalization-insensitivity (even on
     case-sensitive APFS), Linux `ext4` `casefold`, Docker/WSL bind mounts, and
     NTFS per-directory case sensitivity (`FILE_CS_FLAG_CASE_SENSITIVE_DIR`)—and
     fail closed on any collision without destroying `<target>`'s per-directory
     case-sensitivity flag.
   - **Target Windows filename & symlink rules:** When targeting Windows
     volumes, reject drive/UNC forms, forbidden characters (`< > : " | ? *` and
     control chars `0x00–0x1F`), trailing spaces or dots, and Windows reserved
     device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`, with
     or without extensions) across both tree entry names and symlink target path
     segments (including rejecting NTFS Alternate Data Stream `:` characters).
     On POSIX volumes these rules do not block valid POSIX trees, and on Windows
     or macOS clean subtrees (such as `linux-sdk:/usr/bin`) check out cleanly
     even when untouched sibling subtrees contain incompatible names.
4. **Materialization & CoW Verification Policy:**
   - **Directories:** Created with `0755` (Unix).
   - **Empty files (`size == 0`):** Created directly (`create_new(true)`), mode
     set to `0755` if `executable == 1`, else `0644`. No `ChunkMap` or
     `BlobStore` read is performed.
   - **Single-chunk files (`chunk_count == 1`):**
     - Call `BlobStore::try_clone_into(chunk_digest, &staged_path)`.
     - On `CloneOutcome::Cloned`: set mode (`0755` / `0644` on Unix; normal
       writable file attributes on Windows) on the newly independent target
       inode without touching the store blob. By default, CoW checkout trusts
       write-time BLAKE3 verification performed during `BlobStore::put_if_absent`
       plus read-only blob permissions (`0444` on Unix) so OS reflinks stay O(1)
       without re-reading file bytes through userspace. When `--verify` is
       passed, Loom additionally streams and hashes the cloned output against
       `File.file_digest` before publish, aborting and deleting staging on any
       mismatch.
     - On `CloneOutcome::Unsupported`: open `BlobStore::open_read(chunk_digest)`,
       stream into `staged_path` (`create_new(true)`) while verifying
       `BLAKE3(bytes) == file_digest` and byte count == `size`, then set mode.
     - On any `Err(BlobError)`: abort immediately, remove the staging directory,
       and return a non-zero error.
   - **Multi-chunk files (`chunk_count > 1`):**
     - Create `staged_path` (`create_new(true)`).
     - For each `(expected_len, chunk_digest)` in the pinned `ChunkMap`, stream
       from `BlobStore::open_read(chunk_digest)` into `staged_path`, verifying
       both `actual_len == expected_len` and `BLAKE3(chunk_bytes) ==
       chunk_digest`, while feeding the same bytes into a running whole-file
       `blake3::Hasher`.
     - Verify `total_bytes == File.size` and `whole_hasher.finalize() ==
       File.file_digest`. Set portable file mode (`0755` / `0644` on Unix).
   - **Symlinks:**
     - On Unix, create a relative symlink using the canonical POSIX `/` target.
     - On Windows, translate wire `/` separators to `\`, validate all target
       segments against Windows reserved names and `:`, and determine
       `CreateSymbolicLinkW` file-vs-directory kind by resolving the symlink
       target inside the projected `Tree` (`Directory` ->
       `SYMBOLIC_LINK_FLAG_DIRECTORY`; `File` -> file symlink; **dangling inside
       the projected root -> fail closed on Windows** with an actionable
       `miette` diagnostic because Win32 cannot safely create an untyped
       dangling symlink). On Windows hosts lacking symlink privileges or
       Developer Mode, fail closed with an actionable diagnostic rather than
       silently omitting the link.
   - **Independent files only (settled MAP default):** Per
     `ax:independence-over-aliasing`, every file in `staged_path` is an
     independent ordinary file (CoW reflink or verified copy; no hardlinks, no
     `.loom-receipt`, no checkout leases).
5. **Publish & telemetry:**
   - Atomically publish the staged directory (or staged single `File`) to
     `<target>`, preserving NTFS per-directory case-sensitivity flags when
     populating a pre-existing empty non-mount-point directory.
   - Record best-effort advisory `usage` recency/frequency updates in a separate
     short SQLite transaction (`50 ms` busy timeout; skipped cleanly on
     `?immutable=1`).
   - Release `LOCK_SH`.
   - Print honest telemetry: resolved ref, `snapshot_id`, canonical
     `blake3:<64-hex>` tree digest, projected subpath, file counts and bytes
     broken down by strategy (CoW cloned vs. copied vs. stream-assembled vs.
     empty/symlinks), and elapsed time. Never report guessed physical disk
     savings.

#### `loom verify`

Provides explicit on-demand integrity scrubbing of `~/.loom/store/v1/` under
`LOCK_SH` without mutating store state (fully compatible with read-only
`?immutable=1` mounts):

- Streams every chunk blob through `BlobStore::open_read` and verifies
  `BLAKE3(bytes) == digest` (catching silent disk bitrot or external tampering
  even for single-chunk blobs normally materialized via CoW clone).
- Verifies every `objects` row satisfies `BLAKE3(bytes) == digest` and decodes
  as canonical RFC 0001 `Tree` or `ChunkMap` framing, and checks consistency of
  rebuildable index tables (`tree_edges`, `map_chunks`, `chunk_map_index`).
- Verifies every `snapshots/*.meta` file's trailing BLAKE3 checksum and
  consistency against `catalog.sqlite` and `BlobStore`.
- Exits non-zero with exact corrupted `blake3:<64-hex>` digest or snapshot
  diagnostics if any check fails.

#### `loom catalog rebuild`

Reconstructs a missing or corrupted `catalog.sqlite` under `LOCK_EX` from
`snapshots/*.meta`, `BlobStore`, and live `journal/*.loom-journal` files as
specified in §4, repopulating `objects`, `tree_edges`, `map_chunks`,
`chunk_map_index`, `snapshots`, `snapshot_maps`, and `pins` (including State 4
`'reserved'` pins and in-flight RFC 0003 syncs).

### 6. Benchmark Gates for Deferred Optimizations

Loom intentionally ships the simplest correct loose-chunk + streaming baseline
first and gates three performance optimizations behind explicit empirical
criteria.

#### Gate 1: FastCDC Profile Selection

During Stage 2 (required before Stage 3 `available`), run the Stage 2 empirical
benchmark suite across four configurations to finalize `profile_id = 1` (safe to
settle empirically in Stage 2 because RFC 0001 decouples canonical `Tree`
identity from `profile_id`):

- `64 / 256 / 1024 KiB` (normalization 1)
- `128 / 512 / 2048 KiB` (normalization 1 — starting baseline)
- `256 / 1024 / 4096 KiB` (normalization 1)
- Whole-file CAS control (no sub-file chunking)

**Workloads:** real compiler toolchains (many small headers + large binaries),
multi-version dependency upgrades, incremental build outputs (`target/`), and
large binaries with small prepended/interior insertions.

**Required measurements:** singleton chunk count and total bytes, incremental
unique bytes added across versions, actual filesystem volume growth (capturing
block slack and metadata overhead), inode consumption, p95 `ingest` latency, p95
`checkout` latency (on both CoW and non-CoW volumes), `gc` mark/sweep latency,
and peak temporary disk space during `loom sync`.

#### Gate 2: Tiny-Chunk SQLite `small_blobs` Backend (`< 4 KiB`)

Loose files under `4 KiB`—which include both tiny whole files and short trailing
tail chunks of multi-chunk files—incur filesystem block rounding and inode
overhead. If needed, `BlobStore` can route chunks `< 4 KiB` into a SQLite
table `small_blobs(digest BLOB PRIMARY KEY, bytes BLOB NOT NULL)` inside the
store.

- **Boundary invariant:** `small_blobs` lives strictly behind `BlobStore`. It
  never embeds payload bytes inside RFC 0001 `Tree` objects and remains
  invisible to wire digests and future remote object keys.
- **Activation gate:** Enable **only if** the Stage 2 empirical benchmark suite
  shows **`>= 20%` reduction in total store disk footprint OR `>= 20%`
  improvement in p95 checkout time**, with **`<= 10%` regression** in ingest,
  checkout, or GC latency.

#### Gate 3: Optional Bounded Whole-File CoW Accelerator

On CoW filesystems (APFS, Btrfs, XFS, ReFS), repeated checkouts of the *same*
large multi-chunk file currently re-stream and re-hash its chunks every time.
An optional, byte-budgeted whole-file CoW cache (`accel/<file_digest>`) can
accelerate repeated multi-chunk checkouts without violating
`ax:optional-acceleration`:

- **Single-write cold-miss rule:** On a multi-chunk cache miss, Loom still
  stream-assembles directly into the staged checkout destination (never writing
  a cache file first and copying second). Only if the staged destination is on a
  same-volume CoW filesystem and the admission policy permits it does Loom
  CoW-clone the verified file *back* into the bounded accelerator before
  publishing—resulting in one data write, never two.
- **Deletability invariant:** Deleting the entire accelerator directory at any
  time must leave every snapshot bit-identically materializable with zero
  broken catalog references.
- **Activation gate:** Build and enable **only if** real-world Stage 3
  workloads demonstrate a material p95 checkout improvement on repeated
  multi-chunk checkouts that justifies the cache eviction complexity and bounded
  disk cost.

## Drawbacks

- **No free workspace space sharing on non-CoW filesystems (ext4, standard
  NTFS).** Independent files (CoW where available, verified streaming copies on
  ext4 and standard NTFS; no hardlinks) are the settled MAP default per
  `ax:independence-over-aliasing`. Checking out the same artifact into three
  directories on ext4 or NTFS therefore consumes 3x workspace blocks (while
  `~/.loom/store` still deduplicates across snapshots). Non-CoW space sharing
  (weighing an opt-in immutable boundary against a Phase 4 userspace VFS)
  remains an open design thread we are continuing to explore—see *Real-Use
  Observation (Evaluate in Stage 3)* and *Future Possibilities*.
- **Repeated multi-chunk checkouts pay streaming I/O until Gate 3 triggers.**
  Until and unless Gate 3 justifies the optional bounded CoW accelerator,
  checking out a `2 GiB` multi-chunk binary ten times reads and writes `2 GiB`
  ten times, even on APFS or Btrfs.
- **Loose-file inode and block-slack overhead prior to Gate 2.** Storing every
  chunk (including `< 4 KiB` tails) as a loose file pays per-file block rounding
  and inode cost on small-file-heavy trees until Gate 2 is measured.
- **Exclusive mutator locking blocks readers as well as writers.** Holding
  `LOCK_EX` across `ingest`, `gc`, or a multi-GiB `loom sync` eliminates CAS GC
  and swap races simply and reliably in MAP v1, at the cost of blocking
  concurrent `loom checkout` and `loom status` readers as well as other writers
  until the mutator completes.
- **Dual metadata persistence cost for Tier 1 pins.** Exporting full canonical
  `Tree` and `ChunkMap` closures to `snapshots/<id>.meta` on Tier 1 pin commits
  and in-flight syncs adds modest disk overhead and write work compared to a
  SQLite-only store, trading commit cost for guaranteed empty-DB recoverability
  (while unnamed Tier 3 ingests and caches skip `.meta` export).
- **Bundled SQLite build footprint.** Compiling `rusqlite` with `bundled` adds
  a C compiler build dependency and roughly `1–2 MiB` to the binary compared to
  a pure-Rust embedded key-value store.

## Rationale and Alternatives

### 1. Catalog Engine: Bundled SQLite (`rusqlite`) vs. `redb` vs. Flat Files

- **`redb` (steelmanned):** Pure Rust (no C compiler needed), rock-solid ACID
  B-tree transactions, zero SQL overhead, and a clean typed table API. Loom's
  earliest exploration selected `redb` for these exact reasons. However, Loom's
  catalog quickly outgrows simple key-value lookups: `loom gc` and
  `loom gc --dry-run` need multi-hop reachability walks
  (`snapshot -> root_tree_digest -> Tree -> File -> snapshot_maps -> map_chunks`),
  RFC 0004 needs three-tier retention queries across `pins`, live
  `lockfile_roots`, and cost/frequency-aware Tier 3 budgets while protecting
  shared chunks, `loom status` / `loom cache` need logical vs.
  unique/reclaimable byte accounting per root, and operators benefit hugely from
  being able to inspect a stuck store with standard `sqlite3` tooling.
  Implementing and debugging secondary indexes and graph queries by hand in
  `redb` adds bespoke code with worse diagnostics. Bundled SQLite (`rusqlite`
  with `bundled`) gives Loom recursive CTE reachability, relational integrity
  (`foreign_keys = ON`), battle-tested WAL crash durability, and a ready home
  for `small_blobs` if Gate 2 passes.
- **Flat files only (steelmanned):** Git-style loose object files and ref files
  eliminate database corruption blast radius entirely. As a *primary* catalog,
  however, flat files make GC reachability, `(file_digest, profile_id)` lookups,
  and three-tier retention slow and fragile across tens of thousands of objects.
  Loom gets the durability benefit of flat files for Tier 1 pins via
  `snapshots/<id>.meta` without giving up indexed queries.

### 2. CoW Crate: `reflink-copy` Directly vs. `copy_on_write` Wrapper

- **`copy_on_write` wrapper (steelmanned):** Offers a convenient high-level API
  (`reflink_file_sync`) that papers over platform differences.
- **Why `reflink-copy` directly wins:** On Unix, `copy_on_write` merely wraps
  `reflink-copy` anyway, while adding an extra layer that obscures OS error
  codes. `reflink-copy` already implements Linux `FICLONE`, macOS APFS
  `clonefile`, and Windows ReFS block cloning directly. Calling `reflink-copy`
  directly inside `LooseBlobStore::try_clone_into` lets Loom separate
  `CloneOutcome::Unsupported` from hard I/O failures cleanly and validate
  Windows ReFS Dev Drive behavior and error codes firsthand without an
  intermediary wrapper masking failure modes.

### 3. Acceleration: Optional Bounded CoW Accelerator vs. Mandatory Two-Layer Cache

- **Mandatory Layer 2 whole-file cache (steelmanned):** Maintaining both a
  chunk store (Layer 1) and a mandatory assembled whole-file cache (Layer 2)
  would make every repeated checkout CoW-clonable on APFS/Btrfs/ReFS, even for
  multi-chunk files.
- **Why mandatory Layer 2 fails on disk math:** Consider a single unique
  `10 GiB` multi-chunk artifact:
  - Layer 1 (canonical chunks): `10 GiB`
  - Mandatory Layer 2 (assembled whole file): `+10 GiB` (`20 GiB` inside the
    store before a single checkout exists—**2x amplification**)
  - Workspace checkout on ext4/NTFS (or after workspace edits): `+10 GiB`
    (**`30 GiB` = 3x amplification**); during an in-place `loom sync` with
    sibling staging, transient peak usage reaches **`40 GiB` (4x)**.
  - Even on CoW filesystems, **50 versions of a `2 GiB` artifact with 90% chunk
    overlap** require only `~11.8 GiB` in canonical chunks (`2 + 49 × 0.2 GiB`),
    yet if all 50 versions are checked out simultaneously as independent whole
    files from Layer 2, their distinct extents still occupy **`100 GiB`** on
    disk. Worse, evicting an entry from Layer 2 does *not* free physical blocks
    on APFS or Btrfs while any checked-out clone still references those blocks,
    meaning LRU byte accounting tracks cache *filenames* rather than reclaimed
    storage.

Loom's single-chunk direct CoW + multi-chunk direct streaming + optional bounded
CoW-back-clone accelerator (Gate 3) keeps canonical storage at **1x** and never
writes a cold-miss multi-chunk file twice.

### 4. Workspace Safety: Independent CoW/Copy vs. Read-Only Hardlinks

- **Read-only hardlinks (steelmanned):** Hardlinks provide near-instant,
  zero-extra-block checkouts on ext4 and standard NTFS—the exact filesystems
  that lack CoW reflinks.
- **Why excluded from default MAP:** Under a single user UID, `0444` hardlinks
  can be `chmod +w`'d by any tool or user, silently corrupting both the store
  and every sibling project sharing the inode; xattrs and ACLs are also aliased.
  Moreover, hardlinks cannot materialize multi-chunk FastCDC files anyway,
  creating a jarring split where small files in a checkout are read-only traps
  while large files are mutable independent files. Eliminating hardlinks from
  the default contract—settling independent files (CoW or copy) as the MAP
  default per `ax:independence-over-aliasing`—immediately eliminates
  `loom detach`, `.loom-receipt` workspace files, and brittle path-based checkout
  leases. Because non-CoW space sharing still matters for ext4/NTFS users, we
  continue exploring an opt-in immutable boundary versus a Phase 4 userspace VFS
  rather than compromising the default safety contract.

### 5. Platform Compatibility: Target-Volume Projection vs. Blanket Strict Rejection

- **Blanket strict-portable rejection everywhere (steelmanned):** Rejecting
  Windows reserved names (`CON`, `NUL`, etc.) and case/Unicode collisions on
  every OS—even when ingesting or checking out on Linux—offers one uniform rule
  and catches cross-platform breakage immediately.
- **Why the Bundler/Cargo-style split wins:** Developers on macOS and Windows
  routinely fetch Linux OCI layers or cross-compilation sysroots into local
  storage, or check out clean subtrees like `linux-sdk:/usr/bin` while leaving
  Linux-only sibling paths untouched. Splitting storage validity (RFC 0001: any
  valid UTF-8 POSIX tree is storable anywhere), declared authoring compatibility
  (RFC 0004: `loom lock` validates recipes against declared `platforms`), and
  target-volume projection (RFC 0002: `loom checkout` inspects the actual target
  volume fail-closed—honoring case-sensitive APFS and NTFS per-directory case
  sensitivity where supported) gives cross-platform recipes early authoring
  safety without needlessly blocking valid single-platform trees or clean
  subtree checkouts.

### 6. CoW Clone Verification: Write-Time Trust + Opt-In `--verify` vs. Always Re-Hashing

- **Always re-hashing cloned files on checkout (steelmanned):** Reading back
  every CoW-cloned file in userspace and verifying its BLAKE3 digest would catch
  silent disk bitrot or external `chmod` tampering inside `chunks/` before a
  single workspace file is published.
- **Why write-time trust + opt-in `--verify` + `loom verify` wins:** OS reflinks
  (`clonefile`, `FICLONE`, ReFS block clone) are fast precisely because they
  clone extent metadata in-kernel without paging file payloads through userspace.
  Forcing a full userspace read and hash on every single-chunk clone turns an
  O(1) metadata operation into an O(N) disk read, erasing most of CoW's latency
  win on 10,000-file trees. Trusting write-time `put_if_absent` verification and
  read-only `0444` blob permissions by default—while always verifying streaming
  fallbacks and multi-chunk assemblies on the fly and offering explicit
  `loom checkout --verify` plus store-wide `loom verify`—keeps default checkouts
  fast without sacrificing an auditable end-to-end verification story.

### 7. What If We Used Whole-File CAS Only (No FastCDC)?

Whole-file CAS would allow *every* file to be CoW-cloned directly without
streaming assembly, simplifying the store dramatically—at the cost of zero
sub-file deduplication when a `2 GiB` binary, archive, or model file shifts by
a few kilobytes. Gate 1 explicitly includes whole-file CAS as a benchmark
control so FastCDC must demonstrate its real-world space savings rather than
being accepted on faith.

## Prior Art

- **BorgBackup & Restic:** Pioneered portable content-defined chunking
  (Buzhash / Rabin) into deduplicated chunk stores with separate metadata
  indexes. Loom adopts FastCDC v2020 for higher throughput and adds direct OS
  CoW cloning for single-chunk files to serve active developer workspaces rather
  than cold archival restores.
- **OSTree & Nix:** OSTree achieves zero-copy hardlinked checkouts on ext4 by
  relying on root ownership and read-only bind mounts; Nix protects `/nix/store`
  via a privileged build daemon and separate store ownership. Both illustrate
  why a rootless, daemonless single-user CLI cannot safely expose authoritative
  store objects via hardlinks into writable user workspaces.
- **pnpm & uv:** Package managers that prefer OS CoW reflinks (`clonefile` /
  `FICLONE`) and fall back across filesystems, documenting real-world edge cases
  with cross-volume `EXDEV`, Windows filesystem semantics, and hardlink mutation
  hazards in developer build tools.
- **Git:** Separates canonical content-addressed object framing from local
  storage optimizations (loose objects vs. packfiles) and rebuildable indexes—a
  discipline Loom mirrors via `BlobStore`, `objects`, and `snapshots/<id>.meta`.

## Unresolved Questions

### Load-Bearing (Must Settle Before Stage 2)

None. All Stage 1 architectural contracts for RFC 0002 are settled; empirical
profile selection, platform validation, and physical storage tuning proceed
during Stage 2 without blocking Stage 1 acceptance.

### During Stage 2 (Required Before Stage 3 `available`)

- **FastCDC profile winner (Gate 1):** Empirical comparison in the Stage 2
  empirical benchmark suite across `64/256/1024`, `128/512/2048`, and
  `256/1024/4096 KiB` against a whole-file CAS control on real toolchains,
  dependency upgrades, incremental builds, and shifted large binaries. Deferring
  this empirical choice to Stage 2 is safe because RFC 0001 decouples canonical
  `Tree` identity (`file_digest`) from `profile_id`, so finalizing
  `profile_id = 1` never invalidates wire identity or lockfile digests.
- **Empirical Windows 11 Dev Drive ReFS validation of `reflink-copy`:** Direct
  testing of `reflink-copy` on Windows 11 Dev Drive (ReFS), specifically
  verifying behavior on single-chunk files whose lengths are not multiples of
  the ReFS cluster size (`4 KiB` / `64 KiB`), exact Win32 error codes for
  unsupported vs. hard-failure paths, and cleanup of partial target files on
  error.
- **Exact `snapshots/<id>.meta` binary encoding and physical SQLite DDL:**
  Finalize the wire encoding of `.meta` records (whose logical payload,
  multi-pin atomic rewrite, leftover-`.meta` GC boundary, and
  `loom catalog rebuild` + journal replay semantics are settled in §4), physical
  SQLite index/storage tuning (such as `WITHOUT ROWID`), and the automated
  wipe-and-rebuild verification harness.
- **Tiny-chunk SQLite `small_blobs` evaluation (Gate 2):** Measure in the
  Stage 2 empirical benchmark suite whether `< 4 KiB` chunks (including
  multi-chunk tails) meet the `>= 20%` footprint or checkout gain threshold with
  `<= 10%` regression.

### Real-Use Observation (Evaluate in Stage 3)

- **Optional bounded whole-file CoW accelerator (Gate 3):** Measure whether
  repeated multi-chunk checkout workloads occur frequently enough in real usage
  to justify implementing the CoW-back-clone accelerator and byte-budget eviction
  policy.
- **Non-CoW space sharing (ext4 / standard NTFS):** Independent files (CoW or
  copy; no hardlinks) are the settled MAP default per
  `ax:independence-over-aliasing`; non-CoW workspace space sharing—specifically
  weighing an explicitly opt-in immutable checkout boundary against a Phase 4
  userspace VFS—remains an open design thread we are continuing to explore based
  on Stage 3 ext4 and NTFS usage.

## Future Possibilities

- **Non-CoW space sharing (opt-in immutable boundary vs. Phase 4 userspace
  VFS):** Continuing to explore whether ext4 and standard NTFS users are best
  served by a narrowly scoped, explicitly opt-in immutable checkout boundary or
  by a Phase 4 userspace VFS mounting the exact same RFC 0001 `Tree` and
  `ChunkMap` objects with derived chunk-offset indexes for range reads—delivering
  zero-copy access without compromising the settled independent-file default.
- **Packfile backend behind `BlobStore`:** Compacting cold loose chunks into
  indexed packfiles transparently beneath `BlobStore` to reduce inode pressure
  and speed up store backups.
- **Phase 2 remote push/pull (R2 / S3 registry):** Exporting individual canonical
  `Tree` and `ChunkMap` records from `objects` plus raw chunks from `BlobStore`,
  publishing a root and map-selection manifest last (never uploading
  `catalog.sqlite`).
- **Automated store self-healing (`loom repair`):** Extending baseline
  `loom verify` scrubbing so corrupted chunks can be automatically re-fetched
  from pinned RFC 0004 recipes or Phase 2 remotes.
- **File-type-specific chunking profiles:** Introducing new `profile_id`
  strategies (for example, larger windows for ML weights or format-aware cuts
  for binaries) without invalidating existing `Tree` digests, with
  `snapshot_maps` pinning unambiguous `map_digest` selections per snapshot.
