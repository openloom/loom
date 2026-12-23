# PER 0001 Review & Closure Record

## Evaluator
Independent colleague reviewer (`per-0001-reviewer`) inspecting `plan.md`,
RFCs 0001–0003, all 10 source modules under `src/`, and `tests/vertical_slice.rs`
across two rounds.

## Key Review Findings & Resolutions
Round 1 uncovered **16 real correctness / crash-safety bugs** plus several
tightening items that initial tests had not exercised—all resolved and re-verified
in Round 2 (including a final 3-line `CleaningBackup` fallthrough guard):

1. **Recovery state machine hardening (`src/sync.rs`, `src/journal.rs`):**
   - Verified `T`/`S`/`B` slot identities during `JournalPhase::CleaningBackup`
     and gated it against falling through to State 1/2/3a.
   - Added pre-delete `TreeDigest(B)` verification (honoring `allow_lossy_metadata`)
     to normal `sync_directory` Step 9 and converted State 3a backup/stage
     verification errors into State 4 rather than aborting recovery.
   - Enforced UUID validation and State 4–only gating on `--ack-manual`.
   - Handled `AfterMkdirStageBeforeJournal` (`phase == Preparing`, empty stage)
     via non-recursive `rmdir` in State 1, and enforced `journal.op_uuid == stem`.
   - Added `RENAME_EXCL` / `RENAME_NOREPLACE` and full cleanup on Path B rollback.
   - Switched non-barrier staged files/subdirs on macOS from `File::sync_all()`
     (`F_FULLFSYNC`) to `libc::fsync`, honoring RFC 0003 §9 barrier-only
     `F_FULLFSYNC` and cutting test time by ~33%.
2. **Pre-flight & host metadata (`src/fs_meta.rs`):**
   - Rejected non-writable/non-searchable directories (`0o555`) and unreadable files
     structurally; enforced owner-restricted directory modes (`0o700`) as Class 2.
   - Cached `umask` via `OnceLock` (eliminating multithreaded `libc::umask` races)
     and made `has_macos_extended_acl` fail closed on unexpected OS errors.
3. **Catalog, GC, & verification (`src/catalog.rs`, `src/ops.rs`):**
   - Ordered GC to unlink verified stale `.meta` files before deleting SQLite
     `snapshots` rows.
   - Added `BlobStore` chunk-existence checks, corrupt-journal stem retention for
     reserved pins, and safe temp-DB checkpoint/fsync/swap to `rebuild_catalog`.
   - Added missing-chunk, index-count, and `.meta` chunk checks to `verify_store`,
     store-overlap guard to `ingest_directory`, bare relative path handling
     (`parent_or_dot`) to `checkout`, `LOCK_SH` to `recover --dry-run`, read-only
     startup recovery warning, and SQLite URI escaping.
4. **Wire & `BlobStore` edge cases (`src/wire.rs`, `src/blob.rs`):**
   - Rejected 64-char hex pin identifiers case-insensitively, fixed non-cyclic
     repeated symlink traversal via `ExitSymlink`, added combined case+NFC
     collision detection, fixed `VerifyingReader` zero-length & sticky-error reads,
     and deferred `set_readonly` until after `persist_noclobber`.

## Verification Evidence
- `cargo clippy --all-targets -- -D warnings`: clean (0 warnings).
- `cargo nextest run`: 16/16 passing (9 unit tests + 7 vertical-slice & regression
  integration tests covering E1–E6).
- `rfc-flow check`: passed.

## Scope Remaining Before Stage 2 -> Stage 3 (`available`)
- **PER 0002:** RFC 0004 declarative recipes (`loom.toml`/`loom.lock` with
  `platforms`), HTTPS/raw/TAR/ZIP adapters, `loom lock`/`loom fetch`,
  `loom status`/`loom cache` (logical vs. unique/reclaimable bytes), and
  three-tier GDSF auto-GC (plus `lock:<name>` & pin-vs-lock disambiguation).
- **PER 0003:** Stage 2 empirical benchmark suite (Gate 1 FastCDC bounds, Gate 2
  `small_blobs`) and Windows 11 Dev Drive ReFS + `FileIdInfo` empirical probe,
  plus distilling present-tense contracts into `docs/canon/`.
