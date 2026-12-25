# Local Chunk Store, Catalog, and Safe Materialization

*Authoritative present-tense reference for `~/.loom/store/v1/`, `BlobStore`,
`catalog.sqlite`, `.meta` disaster recovery, and `ingest`/`checkout`/`verify`
(originating in [RFC 0002](../rfcs/0002-local-store-and-materialization.md),
implemented in `src/blob.rs`, `src/chunker.rs`, `src/meta.rs`, `src/catalog.rs`,
and `src/ops.rs`).*

## Store Layout

Resolved via `--store <PATH>`, then `LOOM_STORE`, then `~/.loom/store/v1/`:

```text
~/.loom/store/v1/
├── chunks/xx/<64-hex-blake3>     # Loose content-addressed chunk blobs (read-only 0444)
├── snapshots/<snapshot-id>.meta  # Checksummed Tier 1 / in-flight rebuild exports
├── catalog.sqlite                # Bundled SQLite catalog (WAL, synchronous=FULL)
├── journal/<op-uuid>.loom-journal# RFC 0003 sync crash-recovery journals
├── tmp/                          # Same-volume atomic staging & default ZIP spool
└── lock                          # OS flock (shared readers / exclusive mutators)
```

## `BlobStore` and Chunking Engine

- **Abstraction (`src/blob.rs`):** All chunk reads, atomic verified writes
  (`put_if_absent`), deletes (clearing `FILE_ATTRIBUTE_READONLY` on Windows),
  and OS CoW reflinks (`try_clone_into` via `reflink-copy`) pass through
  `BlobStore`. Unsupported CoW returns `Ok(CloneOutcome::Unsupported)` with no
  partial target file left behind; missing blobs and I/O errors fail hard.
  `open_read` wraps reads in `VerifyingReader`, verifying BLAKE3 on EOF with
  sticky error reporting and safe zero-length buffer handling.
- **Per-chunk sync discipline:** `LooseBlobStore::put_if_absent` writes to
  `tmp/`, verifies BLAKE3, calls `sync_file_regular` (`libc::fsync` on macOS,
  avoiding per-chunk `F_FULLFSYNC` overhead), atomically persists with
  `persist_noclobber`, sets `0444`, and calls `sync_dir_regular` on the shard
  directory (plus `chunks/` when a new shard directory is created). Commit-time
  `F_FULLFSYNC` barriers run on `.meta` (named ingest), `.loom-journal`
  (`sync`), or a batch `sync_dir_barrier(chunks/)` (unnamed ingest, `lock`,
  `fetch`, cold `checkout`) before SQLite WAL commits (`PRAGMA fullfsync = ON`).
- **No `unsafe mmap` (`src/chunker.rs`):** Empty files (`size == 0`) store zero
  blobs and require no `ChunkMap`; files `<= 128 KiB` bypass `StreamCDC`'s
  `2 MiB` ring buffer and reuse `chunk_digest == file_digest`; files `> 128 KiB`
  stream through `fastcdc::v2020::StreamCDC` (`128/512/2048 KiB`, level 1, seed
  0) in a single pass.
- **Stage 2 Gate 2 status:** `SmallBlobsStore` (`< 4 KiB` chunks in SQLite) is
  implemented behind `BlobStore` and benchmarked in
  `docs/per/0003-polish-benchmarks-and-canon/benchmarks.md` (`-35.7%` blocks /
  `-99.8%` inodes on 2,000 tiny files). `LooseBlobStore` remains the default v1
  backend so losing SQLite files never loses chunk payload bytes.

## Bundled SQLite Catalog & Concurrency

- **Engine:** `rusqlite` (`bundled`), `PRAGMA journal_mode = WAL`,
  `PRAGMA synchronous = FULL`, `PRAGMA foreign_keys = ON`, macOS
  `PRAGMA fullfsync = ON`, schema version tracked via `PRAGMA user_version = 2`
  (with additive `1 -> 2` migration on writable open and zero-mutation v1/v2
  read-only compatibility). Read-only inspection opens through
  `open_store_readonly` (`SQLITE_OPEN_READ_ONLY` first, falling back to
  percent-escaped `file:<path>?immutable=1` — handling Windows `\\?\UNC\` —
  only when no non-empty `-wal` file is present).
- **Tables (`src/catalog.rs`):**
  - `objects(kind, digest, bytes)` — authoritative canonical RFC 0001 `Tree`
    (`kind = 1`) and `ChunkMap` (`kind = 2`) bytes.
  - `tree_edges(parent_kind, parent_digest, entry_name, child_kind, child_digest)` —
    rebuildable index covering all `Tree` entries (`1 = Dir`, `2 = File`,
    `3 = Symlink` with `NULL` `child_digest`).
  - `map_chunks`, `chunk_map_index` — rebuildable chunk/profile indexes
    maintained by `ingest`, `lock`/`fetch`, `gc`, and `catalog rebuild`.
  - `snapshots`, `snapshot_maps` — unified snapshot table (`origin IN
    ('local_ingest', 'local_sync', 'remote_recipe')`) with exact 1-to-1
    `map_digest` pinning for every non-empty file.
  - `pins(pin_id, snapshot_id, name UNIQUE NULLABLE, state IN ('reserved',
    'active'), op_uuid, pinned_at, reason)` — Tier 1 explicit pins (with
    optional human reason) and sync reservations.
  - `lockfile_roots(..., volume_root)` and `usage` — Tier 2 weak `loom.lock`
    pointers (referencing a concrete `snapshot_id` plus optional external
    volume root for unmounted-drive protection) and Tier 3 GDSF / advisory
    `last_used_at` telemetry.
- **Locking protocol:** Standard library `File::lock_shared` / `File::lock` on
  `lock`. Readers inspect `journal/` under `LOCK_SH` first and **never**
  upgrade `LOCK_SH -> LOCK_EX` in place; they drop `LOCK_SH`, acquire `LOCK_EX`,
  re-check state, and re-verify resolved rows after re-acquiring `LOCK_SH`.

## Disaster Recovery (`snapshots/<id>.meta` & `loom catalog rebuild`)

- **Strict write order:** `chunks -> snapshots/<id>.meta (LMTA v1/v2 + trailing
  BLAKE3 checksum) -> optional .loom-journal -> catalog.sqlite` last. `.meta`
  uses selective version encoding: `META_VERSION_V1` when no pin on the
  snapshot carries a reason, and `META_VERSION_V2` when any pin carries a
  `reason`, preserving backward readability while round-tripping pin reasons
  across `loom catalog rebuild`.
- **Multi-pin `loom unpin`:** When other pins remain on a snapshot, `.meta` is
  atomically rewritten *before* deleting the SQLite `pins` row so unpinned tags
  never resurrect; when removing the last pin, SQLite deletes first and `.meta`
  unlinks second.
- **`loom catalog rebuild`:** Reconstructs `objects`, `tree_edges`,
  `map_chunks`, `chunk_map_index`, `snapshots`, `snapshot_maps`, and `pins` into
  a temporary SQLite file from `snapshots/*.meta` + live `journal/*.loom-journal`
  (retaining `'reserved'` pins even for corrupt journal stems), verifies every
  referenced chunk exists in `BlobStore`, checkpoints and barrier-fsyncs the
  temp DB, and swaps it atomically into `catalog.sqlite`.

## Materialization & Verification

- **`loom ingest <dir> [--name <tag>] [--reason <text>]`:** Rejects sources
  overlapping the store, walks no-follow, chunks in parallel with `rayon`,
  validates symlink chains, and runs opportunistic auto-GC under the held
  `LOCK_EX`. (`--reason` requires `--name`.)
- **`loom checkout [--manifest] [--offline] [--frozen] [--verify] <ref>[:<subpath>] <target>`:**
  Resolves pins, digests, snapshots, and `loom.lock` artifacts (refusing
  ambiguous bare names that match both a local pin and a different `loom.lock`
  entry). Walks only `subpath` without decoding sibling `Tree` objects. Stages
  into `<target>`'s parent, probes volume case/Unicode-normalization
  sensitivity, clones single-chunk files via CoW (or falls back to verified
  copy), stream-assembles multi-chunk files with chunk + whole-file
  verification, never uses hardlinks or `.loom-receipt`, and publishes
  atomically.
- **`loom verify`:** Opens the store read-only without creating files and
  checks every `objects` digest/decoding, `tree_edges` and `map_chunks` row
  counts, existence and BLAKE3 integrity of every referenced and on-disk chunk,
  and every `snapshots/*.meta` export.

## Platform Validation Notes
Verified end-to-end across all three Tier-1 platforms:
- **macOS APFS NVMe:** `clonefile` CoW reflinks, `renamex_np(RENAME_SWAP)`,
  `F_FULLFSYNC` barriers, `st_flags` checks, and `listxattr` three-class rules.
- **Linux x86_64 XFS & ext4:** `FICLONE` CoW reflinks (and verified copy
  fallback on ext4), `renameat2(RENAME_EXCHANGE)`, `llistxattr` three-class
  rules, and `FS_IOC_GETFLAGS`.
- **Windows Server 2025 NTFS & ReFS (in CI):** verified copy fallback on NTFS,
  real ReFS block cloning (`FSCTL_DUPLICATE_EXTENTS_TO_FILE` on a 4 KiB-cluster
  mounted ReFS VHDX with `FILE_ATTRIBUTE_READONLY` cleared on checkout),
  CoW write isolation, 128-bit `FileIdInfo`, `FindFirstStreamW`, `MoveFileExW`,
  and in-place `loom sync` on ReFS.
