# Loom — Revised Architecture & MAP Plan (Post-Review with Astra 6.3)

## 1. Core Reframing & Revised Vision

**Old promise (physically impossible):** *"Switch between two 10GB build artifacts in 0.1 seconds, using 0 extra disk space"* by reflinking/hardlinking FastCDC chunks directly onto disk.

**Revised promise:** *"Describe an artifact once, materialize exactly the files you need anywhere as ordinary independent files, and deduplicate bytes across versions and projects."*

### Revised Architectural Values (Resolving Real Tensions)
1. **Logical Identity over Physical Layout:** Artifact identity (`Tree` digest) depends only on canonical file paths, portable metadata, and whole-file BLAKE3 digests—never on chunking parameters, timestamps, or local storage layout. Future file-type-specific chunkers never break pinned artifact identities.
2. **Independence over Aliasing:** Every default materialized output is an ordinary, safely mutable, independent file tree (via OS CoW reflink where available, or streaming/copy assembly). No hardlinking into the store—eliminating cross-project corruption and removing any need for `loom detach`.
3. **Two Explicit Durability Models:**
   - *Reconstructible Cache:* Artifacts derived from declarative pinned recipes (`loom.toml` + `loom.lock`) can be evicted under a usage/LRU budget and deterministically rebuilt.
   - *Durable Local State:* Locally ingested/synced snapshots may exist nowhere else and must never be silently evicted by a cache quota.
4. **Optional Acceleration over Mandatory Duplication:** Canonical storage is content-defined chunks. Whole-file CoW acceleration is optional, bounded, and never required to complete a checkout (single-chunk files clone directly from loose blobs; multi-chunk cold misses stream directly into the staged destination without double-writing).
5. **Portability & Reality over Virtualization (for MAP):** Daemonless, rootless single binary on Linux (ext4/btrfs/xfs), macOS (APFS), and Windows (NTFS/ReFS), emitting real files—while preserving clean wire primitives for Phase 2 (R2 remotes), Phase 3 (OCI), and Phase 4 (userspace VFS).

---

## 2. Canonical Data Model & Fixed Binary Wire Format

### Wire Grammar (`v1`)
A small, hand-written, deterministic binary grammar (no `bincode` drift, trivially verifiable across languages):
- **Header:** Magic `b"LOOM"` (4 bytes) + `version: u8 = 1` + `kind: u8` (`1 = Tree`, `2 = ChunkMap`).
- **Primitives:** Unsigned little-endian integers, raw 32-byte BLAKE3 digests, `u32` byte-length-prefixed UTF-8 strings, no trailing bytes.
- **Namespace separation:** Raw file/chunk hashes are plain `BLAKE3(raw_bytes)`. Metadata digests are `BLAKE3(framed_bytes)` (distinct because of the `LOOM\x01<kind>` framing).

### `Tree` Object (`kind = 1`)
Represents a single directory (true Merkle tree — enables subtree checkout `loom checkout <ref>:/bin ./out` and structural subtree dedup):
- `entry_count: u32`
- Entries **strictly sorted by raw UTF-8 name bytes** (reject duplicate names, empty names, `.`, `..`, `/`, `\`, NUL, non-UTF-8 in v1 portable profile):
  - `name: String`
  - `tag: u8`:
    - `1 = Directory`: `tree_digest: [u8; 32]`
    - `2 = File`: `executable: u8` (`0` or `1`), `size: u64`, `file_digest: [u8; 32]`
    - `3 = Symlink`: `target: String` (relative symlink target; validated against root-escape on projection)

### `ChunkMap` Object (`kind = 2`)
Maps a whole file under a specific chunking profile to ordered chunks:
- `file_digest: [u8; 32]`
- `size: u64`
- `profile_id: u32` (pins exact FastCDC v2020 algorithm, normalization level, seed, min/avg/max, Gear table)
- `chunk_count: u32` (0 for empty files, whose `file_digest = BLAKE3(b"")`)
- Ordered `(length: u32, chunk_digest: [u8; 32])` entries (all `length > 0`, checked sum == `size`).
- Note: `(file_digest, profile_id)` is a lookup key; `ChunkMap` itself has a content digest `map_digest = BLAKE3(framed_bytes)`. Durable snapshots pin exact `map_digest` selections so GC and verification are unambiguous even if multiple profiles exist.

### Declarative Recipes & Lockfiles (Outside the Store)
- **`loom.toml` (TOML 1.0):** Human-authored source declarations (`url`, `adapter` / ordered transforms like `gunzip -> untar -> strip_prefix`, optional subpath filter).
- **`loom.lock` (generated TOML 1.0):** Schema version, immutable source digest (BLAKE3 / SHA-256) + byte size, adapter & transform versions, and verified output `tree_digest`. Local chunking profile is excluded from recipe identity.

---

## 3. Storage Layout & Catalog (`~/.loom/store/v1/`)

```text
~/.loom/store/v1/
├── chunks/xx/<blake3>         # Loose content-addressed chunks (write-temp + fsync + atomic rename)
├── snapshots/<id>.meta        # Independent checksummed per-snapshot metadata exports (DB rebuild safety net)
├── catalog.sqlite             # Bundled SQLite (WAL, synchronous=FULL, foreign_keys=ON, busy_timeout)
├── journal/                   # Crash-recovery journals for in-progress sync/mutation ops
├── tmp/                       # Same-store temp staging for chunk writes
└── lock                       # OS flock: shared for readers (held through materialization), exclusive for mutators/GC
```

### Key Storage Decisions
- **`BlobStore` trait:** Exposes verified `put_if_absent`, bounded streaming `open_read`, `delete`, and `try_clone_into` (unsupported CoW is a normal `CloneOutcome::Unsupported`, whereas I/O errors/corruption fail hard). Never leaks store paths into higher layers.
- **FastCDC v2020 starting profile:** `min = 128 KiB`, `avg = 512 KiB`, `max = 2048 KiB`, normalization `1`, seed `0`, per-file reset, pinned Gear tables & golden boundary vectors. **Bypass `StreamCDC`'s 2 MiB buffer** for files `<= 128 KiB` (read directly, single chunk, reuse `chunk_digest` as `file_digest`).
- **Tiny chunks (`< 4 KiB`, including multi-chunk tails):** Keep loose initially; benchmark a SQLite `small_blobs(hash, bytes)` backend later behind `BlobStore` (transparent to wire identity & R2 keys; enable only if `>= 20%` footprint or checkout gain without `> 10%` regression). Never embed payload bytes in `Tree` objects.
- **Bundled SQLite (`rusqlite` `0.44` with `bundled`):** Stores immutable `objects(kind, digest, bytes)` plus rebuildable relational edge tables (`tree_edges`, `map_chunks`), `snapshots`, `tags`, `recipes`, and `usage` (batched LRU recency updates after reads). Because `snapshots/<id>.meta` exports per-snapshot metadata & map selections before destructive `sync`, an empty SQLite DB can be rebuilt from disk without losing durable data.
- **No `mmap` on live user files:** Use bounded streaming reads to eliminate `SIGBUS` UB on concurrent truncation.

---

## 4. Materialization, `loom sync`, & Garbage Collection

### Checkout (`loom checkout <ref>[:<subpath>] <target>`)
- Subtree-native: walks only the requested subtree inside `Tree` objects (untouched siblings are never read).
- **Single-chunk files:** Attempt `BlobStore::try_clone_into` (`reflink-copy`), restoring mode (`+x`) on the independent target; fall back to verified copy.
- **Multi-chunk files:** Stream-assemble chunks directly into the staged file while verifying per-chunk hashes and the full-file `file_digest`.
- **Trust boundaries (fail closed before touching target):** Reject path traversal, absolute paths, Windows drive/reserved names (`CON`, `NUL`, etc.), case/Unicode normalization collisions on target volume, symlink root escapes, archive duplicate paths, expansion/zip-bomb limits, and unsupported file kinds.
- **No hardlinks, no `.loom-receipt` files inside workspaces.**

### `loom sync <dir> [--name <tag>]` Contract
*Guarantee:* A verified, crash-recoverable round trip through the chunk store into ordinary independent files. *Observed outcome (never promised unconditionally):* Space savings via CoW / deduplication.
1. **Preconditions (fail closed):** Trusted, quiescent, local non-root directory outside `~/.loom/store`; reject nested mounts, hardlinked regular files (`nlink > 1`), FIFOs/sockets/devices, unsupported ACLs/xattrs/ADS/reparse points, or unrepresentable permissions.
2. **Quiescence detection:** No-follow traversal, before/after `(dev, ino, size, mtime)` checks, and full final rescan before swap (detects concurrent mutation; fails before touching original).
3. **Commit before touch:** Write chunks, commit durable snapshot ID + checksummed `snapshots/<id>.meta` export (and reserve optional tag) *before* touching `<dir>`.
4. **Stage alongside `<dir>`:** Reify verified tree into a sibling staging dir in `<dir>`'s parent (same volume, avoids `EXDEV`), verify files, fsync files & directories.
5. **Journaled swap:** Write journal (op UUID, parent/source/stage identities, root digest, tag, sibling backup/stage names). Swap using atomic exchange where available, or two-rename (`orig -> backup`, `stage -> orig`; on Windows `MoveFileExW` same-volume write-through without replace, rolling back cleanly on sharing violations). Persist each transition + parent dir fsync.
6. **Crash recovery state machine:** Inspect actual filesystem identities (never blindly trust stale journal):
   - Original intact -> abort & clean stage.
   - Original missing + backup intact -> restore backup.
   - Verified stage installed at original -> finalize commit/tag, then delete backup only after unchanged verification.
   - Ambiguous state -> preserve everything and report exact paths to the user.
7. **Honest telemetry:** Report snapshot/tag, logical/new/reused bytes, clone vs. copy vs. stream-assembled file counts & bytes, elapsed time, and pending cleanup—never inferred physical disk savings.

### Retention & Garbage Collection (`loom gc [--dry-run]`)
- **GC roots:** `durable_snapshots ∪ tags ∪ active_in_flight_ops ∪ pinned_within_budget_cache`.
- Walks `root -> Tree -> subtree -> File -> pinned ChunkMap -> chunks`.
- Reconstructible remote-recipe artifacts are evictable by LRU/size budget (while preserving any chunks shared with durable snapshots); durable local snapshots require explicit `loom forget` / `loom rm` before GC collects them.

---

## 5. Crate Stack (Verified Dec 2026 Versions)

| Role | Crate | Version | Notes |
|---|---|---|---|
| Chunking | `fastcdc` | `5.0.0` | `v2020`, normalization 1, bypass 2 MiB stream buffer for `<= 128 KiB` |
| Hashing | `blake3` | `1.8.9` | SIMD + rayon; no `mmap` on live user files |
| CoW Reflink | `reflink-copy` | `0.1.34` | Direct Linux/macOS/Windows ReFS (test Windows ReFS behavior directly rather than wrapping with `copy_on_write`) |
| Catalog DB | `rusqlite` | `0.44.0` (`bundled`) | WAL, `synchronous=FULL`, recursive CTE reachability, LRU queries |
| Locking / Temp | `fs4`, `tempfile` | `1.1.1`, `3.27.0` | Cross-platform store lock & atomic sibling staging |
| Recipes / Locks | `toml` | `1.2.3` | TOML 1.0 for `loom.toml` and `loom.lock` |
| Acquisition / Archives | `ureq`, `tar`, `zip`, `flate2`, `zstd` | `3.6`, `0.4.47`, `9.10`, `1.1`, `0.14` | Sync streaming HTTP + archive decoders decoupled via visitor/reader adapters |
| CLI UX | `clap` (`4.5`), `anstyle` (`1.0`), `miette` (`7.6`), `thiserror` (`2.0`), `indicatif` (`0.18`), `cliclack` (`0.5`) | latest | Build-time completions/manpages via `clap_complete` / `clap_mangen` |

---

## 6. Phased MAP Action Plan (Riskiest Vertical Slice First)

### Phase 1: Durable Local Core, `sync` Recovery, & GC
*Goal:* Prove an interrupted `loom sync` or concurrent `loom gc` can never cost a user their only copy.
- Implement `BlobStore` (loose chunks + atomic write/rename + verify), SQLite catalog + `snapshots/<id>.meta` export, multi-chunk `ingest`, full `checkout` (streaming/copy), journaled `loom sync` + recovery, and `loom gc --dry-run` / `gc`.
- **Verification gates:** Crash-kill tests after every DB/FS boundary; inject `ENOSPC`, Windows sharing violations, and concurrent GC; wipe `catalog.sqlite` and prove full catalog rebuild from `snapshots/*.meta` + chunks.

### Phase 2: Frozen Wire Format v1 & Subtree Projection
*Goal:* Lock canonical identity and trust boundaries.
- Freeze `LOOM` v1 binary grammar for `Tree` & `ChunkMap`; implement subtree checkout (`<ref>:/subpath`).
- **Verification gates:** Cross-platform golden byte vectors; prove rechunking an identical file under a second profile produces the exact same `Tree` digest; fuzz malformed maps; test path traversal, symlink escape, Windows reserved names, case collisions, and verify untouched sibling subtrees are never read.

### Phase 3: CoW Clone Fast Path & Benchmark Gates
*Goal:* Measure real-world performance & tune chunking before optimizing further.
- Wire `reflink-copy` into `BlobStore::try_clone_into` for single-chunk files; test fallback when CoW is unsupported.
- **Verification gates:** Mutate checked-out files and prove store & sibling checkouts stay bit-identical; force unsupported clones, partial failures, and corrupt-chunk detection; benchmark `64/256/1024`, `128/512/2048`, `256/1024/4096` KiB vs. whole-file CAS across real toolchains, dependency upgrades, incremental builds, and large binary insertions (measuring singleton bytes/count, incremental unique bytes, actual volume growth, inodes, p95 checkout, ingest, GC, peak `sync` space). Only enable `small_blobs` SQLite table if it meets the `>= 20%` gain / `<= 10%` regression gate.

### Phase 4: Declarative Recipes, Remote/Archive Adapters, & Auto-Collection
*Goal:* Fulfill Turn 0's end-to-end MAP demo.
- Implement decoupled acquisition (`ureq` HTTPS) and archive interpretation (`raw`, `tar` + `gz`/`zstd`, `zip`) adapters feeding the same ingest pipeline.
- Implement `loom.toml` / `loom.lock` generation, verification, and rebuild; implement budget/LRU auto-collection for reconstructible artifacts while strictly protecting durable local snapshots and shared chunks.
- **Verification gates:** Wipe `~/.loom/store` and rebuild pinned toolchain archives deterministically with identical `Tree` digest; reject tampered bytes, escaping links, duplicate archive entries, and zip/decompression bombs; prove durable & shared chunks survive cache eviction.

### Phase 5 (Conditional): Optional Bounded Whole-File CoW Accelerator
*Goal:* Accelerate repeated multi-chunk checkouts *only* if Phase 3 benchmarks show real benefit.
- On multi-chunk cold miss, assemble directly into staged target; if same-volume CoW is supported and policy justifies it, CoW-clone the verified file into a bounded accelerator before publishing (one assembly write, never two).
- **Verification gates:** Enforce byte budget; delete accelerator completely and prove bit-identical outputs with zero broken references.

---

## 7. Roadmap Integrity (Beyond MAP)
- **Phase 2 (R2 Remote & Cargo-like Registry):** Export individual canonical `Tree`/`ChunkMap` records + raw chunks, publishing root + map-selection manifest last (never upload SQLite).
- **Phase 3 (OCI / Docker Compatibility):** Explicitly recognize that OCI layers are tar *changesets* (whiteouts + full metadata) with compressed-blob and uncompressed `DiffID` commitments. Exact `docker pull` digest compatibility requires either retaining original tar bytes/structure or publishing a new Loom-synthesized image with new digests.
- **Phase 4 (Userspace VFS):** Mount the same `Tree` and `ChunkMap` objects with derived offset indexes for range reads.
