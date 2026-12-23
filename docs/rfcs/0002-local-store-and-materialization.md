---
stage: proposal
axioms:
  - ax:independence-over-aliasing
  - ax:optional-acceleration
  - ax:portability-and-reality-first
requires:
  - 0001 >= accepted
---

# RFC 0002: Local Chunk Store, Catalog, and Safe Materialization

## Summary

This RFC defines Loom's local storage layout (`~/.loom/store/v1/`), the
`BlobStore` trait encapsulating loose FastCDC v2020 content-addressed chunks,
a bundled SQLite catalog backed by independent checksummed per-snapshot `.meta`
exports for empty-database disaster recovery, and the `loom ingest` /
`loom checkout` contracts. Materialization emits ordinary, safely mutable,
independent files—using OS Copy-on-Write (CoW) reflinks directly for
single-chunk files and verified single-pass streaming assembly for multi-chunk
files, with no hardlinks, no `.loom-receipt` workspace sentinels, and no
`loom detach` command. Performance optimizations beyond this baseline—tiny-chunk
SQLite packing (`small_blobs`) and an optional bounded whole-file CoW
accelerator—are designed into the architecture's seams and gated behind
explicit empirical benchmarks.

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

Loom's local engine must therefore honor three constitutional principles from
the start: every default checkout is an independent, ordinary file tree
(`ax:independence-over-aliasing`), canonical storage is chunks with whole-file
CoW acceleration strictly optional and bounded (`ax:optional-acceleration`), and
the baseline works daemonless and rootless across Linux, macOS, and Windows by
emitting real files (`ax:portability-and-reality-first`).

This RFC owns `~/.loom/store/v1/`, `BlobStore`, FastCDC ingestion, the SQLite
catalog and `.meta` disaster-recovery layer, and `loom ingest` / `loom checkout`.
Canonical `Tree` and `ChunkMap` binary framing belongs to RFC 0001; in-place
directory replacement (`loom sync`) and its swap journal belong to RFC 0003;
declarative `loom.toml` / `loom.lock` recipes, remote/archive adapters, and
two-tier retention GC (`loom gc`) belong to RFC 0004.

## Guide-Level Explanation

### A Running Workflow

Suppose a developer maintains a cross-compiler toolchain in `./sdk` containing
roughly 12,000 small headers and scripts (`<= 128 KiB`) alongside a dozen large
compiler binaries and static libraries (`20 MiB`–`300 MiB` each).

First, they capture a durable local snapshot:

```sh
loom ingest ./sdk --name sdk-1.0
```

Loom walks `./sdk` without following symlinks, chunks each regular file with
FastCDC v2020, stores unique chunks into `~/.loom/store/v1/chunks/`, builds the
canonical per-directory Merkle `Tree` and `ChunkMap` objects defined by RFC
0001, writes a checksummed per-snapshot recovery export to
`~/.loom/store/v1/snapshots/<id>.meta`, and commits the snapshot and `sdk-1.0`
tag into `catalog.sqlite`. It prints honest, directly measured telemetry:

```text
Snapshot:  snap_01jfk7w4q2n8... (tag: sdk-1.0)
Tree:      b3:9c4a...e102
Logical:   3.84 GiB (12,418 files: 14 empty, 12,391 single-chunk, 13 multi-chunk)
Stored:    3.84 GiB new chunks, 0 B reused
Elapsed:   1.9s
```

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

The first command is **subtree-native**: Loom resolves `sdk-1.1`, walks only the
root `Tree` and its `bin` child `Tree`, and never reads untouched sibling trees
such as `include/` or `share/` (or any of their chunks). The second command
materializes the full tree into `./work/sdk`.

### The Mental Model: Two Materialization Paths, One Independent Result

Once you accept that OS filesystems clone whole files cleanly but cannot stitch
arbitrary unaligned chunks together via reflinks, Loom's materialization model
falls into place cleanly:

```text
File entry in RFC 0001 Tree
  ├── size == 0                 ──► create empty file (+x if executable)
  ├── chunk_count == 1          ──► BlobStore::try_clone_into (CoW reflink)
  │     (all files <= 128 KiB,        ├── Cloned      ──► restore mode on independent target
  │      plus larger uncut files)     └── Unsupported ──► verified streaming copy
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
  executable bit on the newly independent target inode. On ext4, standard NTFS,
  or across volumes, `try_clone_into` returns `CloneOutcome::Unsupported` and
  Loom falls back transparently to a verified copy.
- **Multi-chunk files stream directly on cold miss.** Rather than maintaining a
  mandatory second store of assembled whole files (which causes 2x–3x disk
  amplification), Loom opens each chunk in order through `BlobStore::open_read`
  and streams it directly into the staged target file, checking every chunk
  digest and the full-file `file_digest` as bytes flow.
- **Every checked-out file is ordinary and independent.** Neither `./scratch/bin`
  nor `./work/sdk` contains hardlinks into the store, `.loom-receipt` sentinel
  files, or registered checkout leases. A user can edit files in `./work/sdk`,
  run `chmod`, move the directory, or delete it with `rm -rf` without ever
  running `loom detach` or risking store corruption.

### Architectural Seams

Three boundaries keep the local engine clean and extensible:

1. **`BlobStore` hides physical chunk layout.** Higher layers never see paths
   inside `chunks/`. Today `BlobStore` stores loose files; if benchmarks justify
   it, a SQLite `small_blobs` tier for `< 4 KiB` chunks or a future packfile
   backend slots behind `BlobStore` without changing a single wire digest,
   catalog query, or remote key.
2. **SQLite is the fast index; `snapshots/<id>.meta` is the durability net.**
   `catalog.sqlite` stores immutable canonical RFC 0001 `Tree` and `ChunkMap`
   bytes alongside rebuildable edge tables (`tree_edges`, `map_chunks`) for fast
   subtree lookup, reachability, and LRU tracking. Because every durable
   snapshot also exports an independent checksummed `snapshots/<id>.meta` file
   before destructive operations, deleting `catalog.sqlite` never destroys a
   durable snapshot: the catalog can be rebuilt from disk.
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
  atomically via `tmp/` before committing destructive operations (such as RFC
  0003 `loom sync` swaps) and as part of durable snapshot commit.
- **`tmp/`:** Resides inside the store root so temp-to-final renames stay on the
  same volume (avoiding `EXDEV`). Orphaned temp files from crashed processes are
  safe to clean under the exclusive store lock.
- **`journal/`:** Reserved for RFC 0003's crash-recovery journals; RFC 0002
  initializes the directory and does not delete active journal entries.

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
- **CoW cloning via `try_clone_into`:** Calls `reflink_copy::reflink` (`0.1.34`)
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
mechanism) uses `fastcdc` (`5.0.0`) with the v2020 normalized chunking
algorithm:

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
   - `file_digest = BLAKE3(b"")`.
   - `ChunkMap` has `chunk_count = 0` and no entries.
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

The catalog uses `rusqlite` (`0.44.0`) compiled with the `bundled` feature so
Loom never depends on host `libsqlite3` versions or compile flags. On every
connection open, Loom executes:

```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
```

Schema migrations are tracked via `PRAGMA user_version`. Opening a store whose
`user_version` is newer than the running binary fails closed with an actionable
diagnostic rather than silently misinterpreting rows.

#### Concurrency Protocol (`flock` + Short Transactions)

Because the filesystem (`chunks/`, `snapshots/*.meta`) and `catalog.sqlite` are
separate persistence layers, Loom coordinates store-wide concurrency using OS
file locks (`fs4` crate) on `~/.loom/store/v1/lock`:

| Operation Class | `lock` Mode | Hold Duration | SQLite Transaction Discipline |
| --- | --- | --- | --- |
| Readers (`checkout`, `list`, `verify`) | **Shared** | Held from ref resolution through full materialization & staged publish | Short read transactions to fetch needed `Tree` / `ChunkMap` rows; release before streaming I/O; optional batched `usage` write transaction after materialization completes |
| Mutators (`ingest`, `sync`, `tag`, `forget`, `gc`) | **Exclusive** | Held across store mutation, `.meta` export, and catalog commit (or GC sweep) | Single atomic SQLite commit transaction *after* all blobs and `.meta` files are fsynced on disk |

This protocol yields three load-bearing guarantees:

1. **Multiple concurrent checkouts proceed in parallel** under the shared lock.
2. **GC can never unlink a chunk being read by an active checkout**, nor sweep
   newly written chunks belonging to an uncommitted ingest, because mutators and
   GC hold the exclusive lock.
3. **Crash consistency between filesystem and database is one-way safe:** Loom
   always writes and fsyncs immutable chunks first, writes and fsyncs
   `snapshots/<id>.meta` second, and commits `catalog.sqlite` last. A crash
   before SQLite commit may leave unreferenced orphan chunks in `chunks/` or
   temp files in `tmp/`—which `loom gc` reclaims later—but can never leave a
   committed catalog snapshot pointing to missing chunks.

Usage recency updates (`usage` table, consumed by RFC 0004's LRU budgets) are
batched into a single short write transaction *after* a checkout succeeds. If
that best-effort telemetry update hits `SQLITE_BUSY` under contention, checkout
logs a debug warning and still succeeds rather than failing a completed read.

#### Logical Schema

The catalog stores exact RFC 0001 canonical object bytes as the authoritative
relational payload and derives edge tables purely as rebuildable indexes:

```sql
-- Authoritative canonical RFC 0001 framed bytes (kind: 1 = Tree, 2 = ChunkMap).
-- Invariant: BLAKE3(bytes) == digest.
-- Uses standard rowid storage so multi-kilobyte BLOBs do not bloat B-tree fanout.
CREATE TABLE objects (
    kind    INTEGER NOT NULL CHECK (kind IN (1, 2)),
    digest  BLOB    NOT NULL CHECK (length(digest) = 32),
    bytes   BLOB    NOT NULL,
    PRIMARY KEY (kind, digest)
);

-- Rebuildable index derived from Tree objects (kind = 1).
CREATE TABLE tree_edges (
    parent_tree  BLOB    NOT NULL CHECK (length(parent_tree) = 32),
    entry_name   TEXT    NOT NULL,
    child_kind   INTEGER NOT NULL CHECK (child_kind IN (1, 2, 3)), -- 1=Dir, 2=File, 3=Symlink
    child_digest BLOB,                                             -- NULL for Symlink
    PRIMARY KEY (parent_tree, entry_name)
) WITHOUT ROWID;
CREATE INDEX idx_tree_edges_child ON tree_edges (child_kind, child_digest);

-- Rebuildable index derived from ChunkMap objects (kind = 2).
CREATE TABLE map_chunks (
    map_digest   BLOB    NOT NULL CHECK (length(map_digest) = 32),
    seq          INTEGER NOT NULL,
    chunk_digest BLOB    NOT NULL CHECK (length(chunk_digest) = 32),
    length       INTEGER NOT NULL CHECK (length > 0),
    PRIMARY KEY (map_digest, seq)
) WITHOUT ROWID;
CREATE INDEX idx_map_chunks_chunk ON map_chunks (chunk_digest);

-- Rebuildable lookup from (file_digest, profile_id) -> map_digest.
CREATE TABLE chunk_map_index (
    file_digest BLOB    NOT NULL CHECK (length(file_digest) = 32),
    profile_id  INTEGER NOT NULL,
    map_digest  BLOB    NOT NULL CHECK (length(map_digest) = 32),
    PRIMARY KEY (file_digest, profile_id)
) WITHOUT ROWID;

-- Committed snapshots (durable local state vs. RFC 0004 reconstructible recipe cache).
CREATE TABLE snapshots (
    snapshot_id    TEXT    PRIMARY KEY,
    root_tree      BLOB    NOT NULL CHECK (length(root_tree) = 32),
    created_at     INTEGER NOT NULL,
    durability     TEXT    NOT NULL CHECK (durability IN ('durable', 'reconstructible')),
    source_summary TEXT
);

-- Exact per-snapshot ChunkMap selections: pins unambiguous map_digest for every
-- non-empty file referenced by a snapshot, even when multiple profiles exist.
CREATE TABLE snapshot_maps (
    snapshot_id TEXT NOT NULL REFERENCES snapshots(snapshot_id) ON DELETE CASCADE,
    file_digest BLOB NOT NULL CHECK (length(file_digest) = 32),
    map_digest  BLOB NOT NULL CHECK (length(map_digest) = 32),
    PRIMARY KEY (snapshot_id, file_digest)
) WITHOUT ROWID;
CREATE INDEX idx_snapshot_maps_map ON snapshot_maps (map_digest);

-- Human-readable mutable tags.
CREATE TABLE tags (
    name        TEXT PRIMARY KEY,
    snapshot_id TEXT NOT NULL REFERENCES snapshots(snapshot_id)
);

-- Batched operation recency (updated after reads; used by RFC 0004 LRU budgets).
CREATE TABLE usage (
    snapshot_id  TEXT    PRIMARY KEY REFERENCES snapshots(snapshot_id) ON DELETE CASCADE,
    last_used_at INTEGER NOT NULL,
    use_count    INTEGER NOT NULL DEFAULT 0
);
```

**Pinning invariant (`snapshot_maps`):** RFC 0001 decouples `Tree` identity
(`file_digest`) from `ChunkMap` (`profile_id` and chunk list). Because multiple
`ChunkMap` objects may exist for the same `file_digest` under different profiles,
every committed snapshot explicitly pins the exact `map_digest` for each
referenced file in `snapshot_maps`. Both `loom checkout` and RFC 0004's
`loom gc` walk `snapshot -> root_tree -> Tree -> File -> snapshot_maps.map_digest
-> map_chunks.chunk_digest`, guaranteeing unambiguous reconstruction and
garbage-collection reachability.

#### Independent `snapshots/<id>.meta` Exports and Empty-DB Rebuild

Because `chunks/xx/<blake3>` holds only raw file chunks—not `Tree` or `ChunkMap`
metadata—wiping or corrupting `catalog.sqlite` would strand durable local
snapshots unless their metadata closure also exists independently on disk.

Every durable snapshot commit (and every RFC 0003 `loom sync` *before* touching
the user's directory) writes `~/.loom/store/v1/snapshots/<id>.meta` atomically
(`tmp/` -> `sync_all()` -> atomic rename -> parent dir fsync). A `.meta` file is
a versioned, self-contained, BLAKE3-checksummed record containing:

- Format header + version + `snapshot_id`, `created_at`, `durability`,
  `source_summary`, `root_tree` digest, and initial tag binding (if any);
- The snapshot's exact pinned `(file_digest -> map_digest)` map selections;
- The complete deduplicated closure of canonical RFC 0001 `Tree` and `ChunkMap`
  framed byte objects reachable from `root_tree`;
- A trailing 32-byte `BLAKE3` checksum covering all preceding bytes.

**Disaster recovery procedure (empty-DB rebuild):** If `catalog.sqlite` is
missing or fails SQLite integrity checks, Loom (via explicit `loom catalog
rebuild` or guided recovery under the exclusive store lock) creates a fresh
database, iterates every `snapshots/*.meta` file, verifies its trailing checksum,
validates every embedded `Tree` and `ChunkMap` digest against its canonical
RFC 0001 bytes, checks that every referenced chunk exists in `BlobStore`, and
repopulates `objects`, `snapshots`, `snapshot_maps`, `tags`, `tree_edges`, and
`map_chunks`. Reconstructible recipe caches (RFC 0004) are deliberately omitted
from `.meta` exports because they can be re-derived from `loom.toml` /
`loom.lock`.

When a user explicitly forgets a durable snapshot (`loom forget`), Loom deletes
the snapshot row from `catalog.sqlite` first and removes `snapshots/<id>.meta`
second; an interrupted forget is therefore conservative (rebuild would keep the
snapshot rather than losing an unforgotten one).

### 5. CLI Contracts: `loom ingest` and `loom checkout`

#### `loom ingest <source> [--name <tag>]`

Ingests a local directory tree `<source>` into `~/.loom/store/v1/` as a durable
snapshot.

1. **Preconditions & traversal:**
   - Acquire exclusive `flock` on `lock`.
   - Verify `<source>` is an existing local directory outside `~/.loom/store`.
   - Traverse without following symlinks (`lstat`).
   - Fail closed on unsupported filesystem entries (FIFOs, Unix sockets, block
     or character devices) and names that violate RFC 0001's portable UTF-8 name
     rules (empty, `.`, `..`, embedded `/` or `\`, NUL, non-UTF-8).
   - Reject absolute symlink targets or symlinks escaping `<source>` under the
     portable v1 profile.
2. **Parallel chunking & blob publication:**
   - Process regular files in parallel (`rayon`) using the three-tier bounded
     streaming path (no `unsafe mmap`).
   - Publish chunks via `BlobStore::put_if_absent`.
   - Fail closed if a file's readable byte length disagrees with its stat size
     or errors mid-read (indicating concurrent mutation or I/O failure).
3. **Merkle tree & durable commit:**
   - Build per-directory RFC 0001 `Tree` objects bottom-up (entries strictly
     sorted by raw UTF-8 name bytes) and `ChunkMap` objects for all non-empty
     files.
   - Generate a unique `snapshot_id`, write and fsync
     `snapshots/<snapshot_id>.meta`, then commit `objects`, `tree_edges`,
     `map_chunks`, `chunk_map_index`, `snapshots`, `snapshot_maps`, and optional
     `tags` in one SQLite transaction.
4. **Telemetry:** Print `snapshot_id`, optional tag, root `tree_digest`, logical
   bytes, newly stored vs. deduplicated chunk bytes, file breakdown (empty /
   single-chunk / multi-chunk), and elapsed time.

#### `loom checkout <ref>[:<subpath>] <target>`

Materializes a full snapshot or an arbitrary subtree into `<target>` as
ordinary, independent files.

1. **Reference & subtree resolution:**
   - Acquire shared `flock` on `lock` and hold it until publish completes.
   - Resolve `<ref>` against `tags.name`, then `snapshots.snapshot_id`, then
     unambiguous `Tree` digest prefix (failing with a clear diagnostic if
     ambiguous or not found). When resolved via a snapshot or tag, load the
     snapshot's pinned `snapshot_maps`; when resolved by raw `tree_digest`,
     select a verified `ChunkMap` per `file_digest` (failing if none exists).
   - If `:<subpath>` is supplied, normalize and validate path segments (no empty
     segments, `.`, `..`, leading `/`, or `\`) and walk only the `Tree` objects
     along that path. Untouched sibling `Tree` objects and their chunks are
     never read from SQLite or `BlobStore`.
2. **Target preconditions:**
   - Fail closed if `<target>` already exists and is non-empty (checkout never
     silently merges into or clobbers an existing workspace).
   - Create a temporary sibling staging directory in `<target>`'s parent
     directory (same volume, ensuring atomic final rename and avoiding `EXDEV`).
3. **Pre-flight Projection Trust Boundaries (Fail Closed Before Touching Target):**
   Before creating a single entry in the staging directory, Loom validates the
   entire target subtree closure in memory and aborts cleanly if any check fails:
   - **Path traversal & separators:** Reject empty names, `.`, `..`, NUL bytes,
     and embedded `/` or `\`.
   - **Absolute & Windows-specific paths:** Reject Unix absolute paths, Windows
     drive prefixes (`C:`), UNC paths (`\\server\share`), trailing spaces or
     dots, and Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`,
     `COM1`–`COM9`, `LPT1`–`LPT9`, with or without extensions) on Windows and
     under strict portable projection.
   - **Case & Unicode normalization collisions:** Within every directory `Tree`,
     detect sibling names that collide under ASCII/Unicode case-folding or
     Unicode normalization (`NFC` / `NFD`) when projecting onto case-insensitive
     or normalizing filesystems (APFS, NTFS, ReFS)—preventing silent overwrite
     of one file by another.
   - **Symlink root escape:** Reject any symlink whose target is absolute or
     lexically ascends above the projected checkout root at any intermediate
     step. All file and directory creation inside the staging tree refuses to
     traverse symlinks (`O_NOFOLLOW` / non-following directory traversal).
   - **Structural & chunk-map integrity:** Reject unknown RFC 0001 entry tags,
     non-canonical or duplicate names, missing pinned `ChunkMap` rows, zero-length
     chunks, or `ChunkMap` length sums that disagree with `File.size`.
4. **Materialization:**
   - **Directories:** Created with `0755` (Unix).
   - **Empty files (`size == 0`):** Created directly (`create_new(true)`), mode
     set to `0755` if `executable == 1`, else `0644`.
   - **Single-chunk files (`chunk_count == 1`):**
     - Call `BlobStore::try_clone_into(chunk_digest, &staged_path)`.
     - On `CloneOutcome::Cloned`: set mode (`0755` / `0644` on Unix; normal
       writable file attributes on Windows) on the newly independent target
       inode without touching the store blob.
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
   - **Symlinks:** Create relative symlink. On Windows hosts without symlink
     privileges or Developer Mode, fail closed with an actionable `miette`
     diagnostic explaining how to enable symlinks rather than silently omitting
     the link.
   - **No hardlinks, no `.loom-receipt`, no checkout leases:** Every file in
     `staged_path` is an independent ordinary file.
5. **Publish & telemetry:**
   - Atomically rename the sibling staged directory (or staged single file, when
     `:<subpath>` resolves to a `File` or `Symlink` entry) to `<target>`. If
     `<target>` is a pre-existing empty directory, remove it before renaming so
     publication behaves uniformly across POSIX and Windows.
   - Record batched `usage` recency in a short SQLite transaction (best-effort).
   - Release the shared `flock`.
   - Print honest telemetry: resolved ref/snapshot/tree digest, projected
     subpath, file counts and bytes broken down by strategy (CoW cloned vs.
     copied vs. stream-assembled vs. empty/symlinks), and elapsed time. Never
     report guessed physical disk savings.

### 6. Benchmark Gates for Deferred Optimizations

Loom intentionally ships the simplest correct loose-chunk + streaming baseline
first and gates three performance optimizations behind explicit empirical
criteria.

#### Gate 1: FastCDC Profile Selection

Before locking `profile_id = 1` for Stage 2, benchmark four configurations:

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
- **Activation gate:** Enable **only if** Phase 3 benchmarks show **`>= 20%`
  reduction in total store disk footprint OR `>= 20%` improvement in p95
  checkout time**, with **`<= 10%` regression** in ingest, checkout, or GC
  latency.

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
- **Activation gate:** Build and enable **only if** real-world Stage 3 / Phase 3
  workloads demonstrate a material p95 checkout improvement on repeated
  multi-chunk checkouts that justifies the cache eviction complexity and bounded
  disk cost.

## Drawbacks

- **No free workspace space sharing on non-CoW filesystems (ext4, standard
  NTFS).** By excluding hardlinks from default materialization, checking out the
  same artifact into three directories on ext4 or NTFS consumes 3x workspace
  blocks (while `~/.loom/store` still deduplicates across snapshots). Non-CoW
  space sharing remains an important open area—see *Unresolved Questions* and
  *Future Possibilities* for potential opt-in immutable boundaries or a Phase 4
  userspace VFS.
- **Repeated multi-chunk checkouts pay streaming I/O until Gate 3 triggers.**
  Until and unless Gate 3 justifies the optional bounded CoW accelerator,
  checking out a `2 GiB` multi-chunk binary ten times reads and writes `2 GiB`
  ten times, even on APFS or Btrfs.
- **Loose-file inode and block-slack overhead prior to Gate 2.** Storing every
  chunk (including `< 4 KiB` tails) as a loose file pays per-file block rounding
  and inode cost on small-file-heavy trees until Gate 2 is measured.
- **Exclusive mutator locking serializes concurrent writes.** Holding an
  exclusive `flock` for `ingest` and `gc` eliminates CAS GC races simply and
  reliably in MAP v1, at the cost of serializing simultaneous ingests.
- **Dual metadata persistence cost.** Exporting full canonical `Tree` and
  `ChunkMap` closures to `snapshots/<id>.meta` on durable commits adds modest
  disk overhead and write work compared to a SQLite-only store, trading commit
  cost for guaranteed empty-DB recoverability.
- **Bundled SQLite build footprint.** Compiling `rusqlite` with `bundled` adds
  a C compiler build dependency and roughly `1–2 MiB` to the binary compared to
  a pure-Rust embedded key-value store.

## Rationale and Alternatives

### 1. Catalog Engine: Bundled SQLite (`rusqlite`) vs. `redb` v5 vs. Flat Files

- **`redb` v5 (steelmanned):** Pure Rust (no C compiler needed), rock-solid ACID
  B-tree transactions, zero SQL overhead, and a clean typed table API. Loom's
  earliest exploration selected `redb` for these exact reasons. However, Loom's
  catalog quickly outgrows simple key-value lookups: `loom gc` and
  `loom gc --dry-run` need multi-hop reachability walks
  (`snapshot -> root_tree -> Tree -> File -> snapshot_maps -> map_chunks`),
  RFC 0004 needs LRU/budget retention queries filtered by durability tier while
  protecting shared chunks, and operators benefit hugely from being able to
  inspect a stuck store with standard `sqlite3` tooling. Implementing and
  debugging secondary indexes and graph queries by hand in `redb` adds bespoke
  code with worse diagnostics. Bundled SQLite (`rusqlite` `0.44.0`) gives Loom
  recursive CTE reachability, relational integrity (`foreign_keys = ON`),
  battle-tested WAL crash durability, and a ready home for `small_blobs` if Gate
  2 passes.
- **Flat files only (steelmanned):** Git-style loose object files and ref files
  eliminate database corruption blast radius entirely. As a *primary* catalog,
  however, flat files make GC reachability, `(file_digest, profile_id)` lookups,
  and LRU retention slow and fragile across tens of thousands of objects. Loom
  gets the durability benefit of flat files via `snapshots/<id>.meta` without
  giving up indexed queries.

### 2. CoW Crate: `reflink-copy` Directly vs. `copy_on_write` Wrapper

- **`copy_on_write` wrapper (steelmanned):** Offers a convenient high-level API
  (`reflink_file_sync`) that papers over platform differences.
- **Why `reflink-copy` (`0.1.34`) directly wins:** On Unix, `copy_on_write`
  merely wraps `reflink-copy` anyway, while adding an extra layer that obscures
  OS error codes. `reflink-copy` `0.1.34` already implements Linux `FICLONE`,
  macOS APFS `clonefile`, and Windows ReFS block cloning directly. Calling
  `reflink-copy` directly inside `LooseBlobStore::try_clone_into` lets Loom
  separate `CloneOutcome::Unsupported` from hard I/O failures cleanly and
  validate Windows ReFS Dev Drive behavior and error codes firsthand without an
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
  the default contract immediately eliminates `loom detach`, `.loom-receipt`
  workspace files, and brittle path-based checkout leases. Because non-CoW space
  sharing still matters for ext4/NTFS users, we keep that design space open for
  an opt-in immutable boundary or Phase 4 userspace VFS rather than compromising
  the default safety contract.

### 5. What If We Used Whole-File CAS Only (No FastCDC)?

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

- **FastCDC profile winner (Gate 1):** Empirical comparison of `64/256/1024`,
  `128/512/2048`, and `256/1024/4096 KiB` against a whole-file CAS control on
  real toolchains, dependency upgrades, incremental builds, and shifted large
  binaries.
- **Windows ReFS validation of `reflink-copy`:** Direct testing of
  `reflink-copy` `0.1.34` on Windows 11 Dev Drive (ReFS), specifically verifying
  behavior on single-chunk files whose lengths are not multiples of the ReFS
  cluster size (`4 KiB` / `64 KiB`), exact Win32 error codes for unsupported vs.
  hard-failure paths, and cleanup of partial target files on error.
- **Non-CoW space sharing strategy (ext4 / NTFS):** Decide whether the MAP
  accepts independent copies on ext4/NTFS cleanly and defers non-CoW space
  sharing to Phase 4 userspace VFS, or whether an explicit opt-in immutable
  checkout boundary warrants a follow-on RFC.
- **Cross-platform projection strictness on POSIX hosts:** Coordinate with RFC
  0001 on whether Windows reserved device names (`CON`, `NUL`, etc.) and
  case/Unicode collisions are rejected unconditionally on all platforms (strict
  portable mode) or enforced per target volume at checkout time.
- **CoW clone read-time verification policy:** Because `try_clone_into` clones
  extents in-kernel without reading bytes through userspace, confirm whether
  default `loom checkout` trusts write-time verification + read-only blob
  permissions (pairing with explicit `loom verify`), or should also expose a
  `--verify` checkout mode that hashes cloned outputs.

### Implementation Details (Settle During Stage 2)

- **Exact `snapshots/<id>.meta` framing and mutable tag persistence:** Pin the
  binary encoding of `.meta` files, how mutable `loom tag` / `loom untag`
  operations are mirrored on disk for empty-DB rebuilds, and the automated
  wipe-and-rebuild verification harness.
- **Tiny-chunk SQLite `small_blobs` evaluation (Gate 2):** Measure whether
  `< 4 KiB` chunks (including multi-chunk tails) meet the `>= 20%` footprint or
  checkout gain threshold with `<= 10%` regression.
- **Parallelism and buffer tuning:** Tune `rayon` concurrency, read buffer sizes,
  and SQLite busy timeouts so parallel ingest/checkout saturates NVMe without
  exhausting file descriptors or thrashing spinning disks.

### Real-Use Observation (Evaluate in Stage 3)

- **Optional bounded whole-file CoW accelerator (Gate 3):** Measure whether
  repeated multi-chunk checkout workloads occur frequently enough in real usage
  to justify implementing the CoW-back-clone accelerator and byte-budget eviction
  policy.
- **Packfile compaction behind `BlobStore`:** Observe whether long-lived local
  stores accumulate enough loose chunks to warrant a compacted packfile tier.

## Future Possibilities

- **Non-CoW space sharing (opt-in immutable boundary or Phase 4 userspace VFS):**
  Either a narrowly scoped, explicitly opt-in immutable checkout boundary or a
  Phase 4 userspace VFS mounting the exact same RFC 0001 `Tree` and `ChunkMap`
  objects with derived chunk-offset indexes for range reads—delivering zero-copy
  access on ext4/NTFS and over remote chunks without compromising default file
  independence.
- **Packfile backend behind `BlobStore`:** Compacting cold loose chunks into
  indexed packfiles transparently beneath `BlobStore` to reduce inode pressure
  and speed up store backups.
- **Phase 2 remote push/pull (R2 / S3 registry):** Exporting individual canonical
  `Tree` and `ChunkMap` records from `objects` plus raw chunks from `BlobStore`,
  publishing a root and map-selection manifest last (never uploading
  `catalog.sqlite`).
- **Store verification and self-healing (`loom verify` / `loom repair`):**
  Scrubbing loose chunks against their BLAKE3 digests and automatically
  re-fetching corrupted chunks from pinned RFC 0004 recipes or Phase 2 remotes.
- **File-type-specific chunking profiles:** Introducing new `profile_id`
  strategies (for example, larger windows for ML weights or format-aware cuts
  for binaries) without invalidating existing `Tree` digests, with
  `snapshot_maps` pinning unambiguous `map_digest` selections per snapshot.
