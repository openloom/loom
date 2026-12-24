# PER 0003: Remaining Should-Fix Hardening, Stage 2 Benchmark Gates, & Canon Distillation

## Scope & Goals

Closes all remaining Stage 2 tightening items from PER 0001, runs RFC 0002 §6's
empirical benchmark gates (Gate 1 FastCDC profile selection & Gate 2
`small_blobs` `< 4 KiB` evaluation) on real APFS NVMe workloads, and distills
present-tense architectural reference truth into `docs/canon/` in preparation
for `2→3` (`accepted → available`) Readiness Steering across RFCs 0001–0004.

### 1. Remaining Should-Fix Hardening
- **`tree_edges` RFC 0002 §4 parity (`src/catalog.rs`, `src/ops.rs`, `src/retention.rs`):**
  Index all three `Tree` entry kinds (`1 = Dir`, `2 = File`, `3 = Symlink` with
  nullable `child_digest`) in `tree_edges`, removing the schema divergence
  flagged in PER 0001 review. Keep composite FK `(parent_kind, parent_digest)
  -> objects(kind, digest)` and filter `child_kind = 1` during recursive
  directory traversal and GC cleanup.
- **Linux `FS_IOC_GETFLAGS` (`src/fs_meta.rs`):** Check `FS_IMMUTABLE_FL`
  (`0x10`) and `FS_APPEND_FL` (`0x20`) on Linux targets inside
  `check_structural_mode_and_flags`, matching macOS `st_flags()` parity.
- **Parameterized `ChunkProfileParams` (`src/chunker.rs`):** Expose
  `chunk_and_store_file_with_profile` (preserving `profile_id = 1` as default)
  so Gate 1 benchmarks test `64/256/1024`, `128/512/2048`, `256/1024/4096 KiB`,
  and whole-file CAS control directly through the production `chunker` +
  `BlobStore` + CoW/streaming materialization path.
- **Gate 2 `SmallBlobsStore` adapter (`src/blob.rs`):** Implement a clean
  `BlobStore` wrapper routing chunks `< 4 KiB` into a SQLite
  `small_blobs(digest BLOB PRIMARY KEY, bytes BLOB NOT NULL)` table so Gate 2
  can be benchmarked apples-to-apples against `LooseBlobStore`—and only
  activated by default if it satisfies the RFC 0002 §6 gate (`>= 20%` footprint
  or p95 checkout improvement with `<= 10%` regression).

### 2. Stage 2 Empirical Benchmark Suite (`examples/stage2_bench.rs`)
Run real measurements on macOS APFS NVMe across four representative workloads:
1. **Toolchain releases (v1 -> v2):** Mix of small header/doc files + multi-MiB
   compiled binaries (`loom` release binary + mutated v2 binary).
2. **Small-file dependency upgrade (v1 -> v2):** 2,000 tiny source/config files
   (`200 B – 3.5 KiB`) with 85% unchanged across versions (stress-testing block
   slack, inodes, and Gate 2 `small_blobs`).
3. **Incremental build output (`target/`-like):** Mix of tiny metadata files +
   1–8 MiB library artifacts across two incremental builds.
4. **Large shifted binary (v1 -> v2):** Two 24 MiB binaries where v2 prepends
   4 KiB and inserts 1 KiB mid-file (stress-testing FastCDC resynchronization
   vs. whole-file CAS).

Measure for every configuration:
- singleton chunk count & bytes,
- incremental unique bytes added in v2,
- actual physical store disk blocks (`st_blocks * 512`, capturing 4 KiB APFS
  block rounding and SQLite/WAL size),
- store file/inode count,
- and ingest time, CoW checkout time, forced-copy checkout time, and GC sweep time.

### 3. Present-Tense Canon (`docs/canon/`)
Distill authoritative descriptive reference truth ("Loom does…", not "we
propose…") for all four RFCs:
- `docs/canon/README.md`
- `docs/canon/wire-format.md`
- `docs/canon/local-store-and-materialization.md`
- `docs/canon/sync-and-recovery.md`
- `docs/canon/recipes-and-retention.md`

## Consequential Expectations
- **E1 (Hardening Parity):** `tree_edges` stores Dir/File/Symlink rows cleanly
  across `ingest`, `verify`, `gc`, and `catalog rebuild` with zero FK errors;
  all existing 21 tests + new `tree_edges` / `SmallBlobsStore` tests pass with
  zero `clippy` warnings.
- **E2 (Gate 1 Decision Grounded in Data):** Empirical measurements across the
  4 workloads clearly distinguish `64/256/1024`, `128/512/2048`,
  `256/1024/4096 KiB`, and whole-file CAS—confirming whether `128/512/2048 KiB`
  remains the best `profile_id = 1` balance or should adjust before Stage 3.
- **E3 (Gate 2 Decision Grounded in Data):** Empirical comparison of
  `LooseBlobStore` vs. `SmallBlobsStore` (`< 4 KiB`) establishes with exact
  numbers whether Gate 2 passes (`>= 20%` footprint or checkout gain, `<= 10%`
  regression) or stays deferred.
- **E4 (Canon Accuracy & Windows ReFS Honesty):** `docs/canon/` accurately
  describes implemented reality, explicitly noting that Windows 11 Dev Drive
  ReFS empirical validation (`reflink-copy` + `FileIdInfo` + `MoveFileExW`)
  remains untested on this macOS host and needs a Windows runner pass before
  claiming Windows ReFS Stage 4 stability.
