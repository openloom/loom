# PER 0003 Review — Hardening, Stage 2 Benchmarks, & Canon Distillation

- **Reviewer:** Independent `code-review` agent (`per-0003-reviewer`)
- **Validation after fixes:**
  - `cargo clippy --all-targets -- -D warnings`: **pass (0 warnings)**
  - `cargo nextest run`: **22/22 passed, 0 skipped**
  - `rfc-flow check`: **pass**
  - `cargo build --release`: **pass**
  - `cargo run --release --example stage2_bench`: **pass (3-iteration median, equal durability barriers)**

## Findings & Resolutions

### Must-Fix (All 3 Resolved)
1. **Linux `FS_IOC_GETFLAGS` ABI width & architecture-specific ioctl (`src/fs_meta.rs`):**
   - *Finding:* Linux kernel writes a 32-bit `int` (`ioctl_iflags(2)`), not `c_long` (breaks 64-bit big-endian), and hardcoded `0x8008_6601` breaks PowerPC/MIPS/SPARC where `_IOC_READ == 0x4000_0000`.
   - *Fix:* Switched to `libc::FS_IOC_GETFLAGS` (from `libc 0.2.192`) and `let mut flags: libc::c_int = 0;`.
2. **Unnamed commit `F_FULLFSYNC` barrier + `EINTR` retry + newly-created shard-dir fsync (`src/fs_meta.rs`, `src/blob.rs`, `src/ops.rs`, `src/retention.rs`):**
   - *Finding:* Unnamed `ingest`, `lock`, `fetch`, and cold `checkout` committed directly to SQLite WAL after regular `libc::fsync` chunk writes with no intervening `F_FULLFSYNC` barrier; `sync_file_regular` / `sync_file_barrier` didn't retry `EINTR`; newly created `chunks/xx` shard dirs didn't fsync parent `chunks/`.
   - *Fix:* Added `EINTR` retry loops and `sync_file_regular` fallback on `ENOTSUP|EINVAL` in `src/fs_meta.rs`; fsynced `self.chunks_dir` when a brand-new shard dir is created in `LooseBlobStore::put_if_absent`; added a single batch-level `sync_dir_barrier(&paths.chunks_dir)?` before `cat.commit_snapshot(...)` on unnamed `ingest`, `lock`, `fetch`, and cold `checkout` (preserving the 25×–50× speedup while closing the power-loss reordering window).
3. **`SmallBlobsStore` durability parity & apples-to-apples Gate 2 benchmark (`src/blob.rs`, `examples/stage2_bench.rs`, `benchmarks.md`):**
   - *Finding:* `SmallBlobsStore` previously used `PRAGMA synchronous = NORMAL` (non-durable on power loss, no `busy_timeout`) and only checkpointed once after v2, skewing Gate 2 ingest timings against per-blob `fsync` in `LooseBlobStore`; single-iteration timings also introduced noise.
   - *Fix:* Configured `busy_timeout(5s)`, `PRAGMA synchronous = FULL; PRAGMA fullfsync = OFF;` + `SmallBlobsStore::flush_barrier()` (`PRAGMA fullfsync = ON; PRAGMA wal_checkpoint(TRUNCATE)` + `sync_dir_barrier`), ran 3-iteration medians in `examples/stage2_bench.rs` with identical durability barriers after v1 and v2 on both backends, and updated `benchmarks.md`.

### Should-Fix / Tightening (All 4 Resolved)
1. **`tree_edges` Dir/File/Symlink test assertions after GC and `catalog rebuild` (`tests/vertical_slice.rs`):** Added explicit `child_kind IN (1, 2, 3)` (including `child_kind = 3 AND child_digest IS NULL`) assertions and `verify_store(&paths)` after both `rebuild_catalog` (`e5`) and `gc_store` (`e6`).
2. **Single-chunk fast path validation & 32-bit safety (`src/chunker.rs`):** Called `chunk_map.validate()?` before returning, guarded `(expected_size + 1)` via `usize::try_from` + `checked_add(1)`, and fixed the `WholeFileControl` doc comment.
3. **`SmallBlobsStore::try_clone_into` avoids reading payload (`src/blob.rs`):** Switched from `SELECT bytes` to `SELECT 1` (`contains_small`).
4. **Canon & benchmark portability polish (`docs/canon/recipes-and-retention.md`, `examples/stage2_bench.rs`, `plan.md`):** Noted optional `sha256` on HTTPS sources in canon, resolved the sample binary via `CARGO_TARGET_DIR` / `current_exe()` in `stage2_bench.rs`, and aligned `plan.md` with the benchmark scope.

## Stage 2 -> Stage 3 Readiness Assessment
- All four accepted RFCs (`0001`–`0004`) are implemented end-to-end, covered by 22 unit/integration tests (including 32 crash-recovery scenarios), lint-clean, empirically validated against Gate 1 & Gate 2 on macOS APFS NVMe, and documented in present-tense `docs/canon/`.
- Honest remaining cross-platform check tracked for Stage 3 (`available -> recommended`): direct Windows 11 Dev Drive ReFS execution.
