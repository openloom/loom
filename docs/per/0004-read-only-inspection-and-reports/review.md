# PER 0004 Review: Read-Only Artifact and Store Inspection (RFC 0005)

## Independent Reviewer
- **Reviewer:** Independent read-only `code-review` agent (`per-0004-reviewer`)
- **Scope:** Full diff implementing RFC 0005 (`src/error.rs`, `src/diag.rs`,
  `src/catalog.rs`, `src/recipe.rs`, `src/ops.rs`, `src/retention.rs`,
  `src/inspect.rs`, `src/main.rs`, `tests/inspection_and_json.rs`).

## Expectations Verified
- **E1 (Zero-Mutation Reads):** Verified across `status`, `status --all`,
  `gc --dry-run`, `recover --dry-run`, `unpin --dry-run`, and `verify` on
  absent stores (`!absent.exists()`).
- **E2 (Typed Store Classification):** Verified `Absent`,
  `IncompleteMissingCatalog`, `UninitializedSchema`, `NewerSchemaVersion`,
  `ReadOnlyUncheckpointedWal`, and `Ready(LiveWal | ImmutableNoWal)`.
- **E3 (Strict Visibility Parity & Bounded Queries):** Verified workspace scope
  from subdirectories, `.git` directory & file (worktree) stopping boundaries,
  strict human/`--json` privacy parity without `--all`, and `disk_chunk_bytes`
  `skipped` unless `--reconcile-disk` is requested.
- **E4 (Uniform Envelope & Exit Codes):** Verified `schema_version = 1` single
  JSON document on `stdout` with empty `stderr`, exit codes `0`/`1`/`2`/`3`
  across `status`, `cache`, `verify`, `gc`, `recover`, `unpin`, `--frozen`,
  integrity failures, and unsupported mutators (`loom::cli::json_unsupported`).
- **E5 (Tier A Latency at Scale — 500 snapshots / 200,000 chunks):**
  - Measured in debug profile on APFS NVMe: **Tier A workspace status = `4 ms`**
    (25× faster than the 100 ms target; no extra SQLite index needed),
    **Tier B global status = `2,121 ms`** (debug build, zero `chunks/` disk
    walk).

## Findings Resolved Before Commit

### Must-Fix (8/8 resolved)
1. **`loom verify` exit code on chunk digest & catalog index mismatches:**
   Mapped `VerifyingReader` `InvalidData` to `LoomError::DigestMismatch` and
   added `LoomError::CatalogIntegrity` (`loom::integrity::catalog_index`,
   `ErrorCategory::Integrity`, exit `2`).
2. **`inspect_gc` & `inspect_recover --ack-manual` on incomplete stores:**
   Enforced `open_state.into_error(paths)` unconditionally on both dry-run and
   apply so `loom gc` never creates an empty catalog and deletes chunks on an
   incomplete store, and never misreports `ReadOnlyUncheckpointedWal` as exit `1`.
3. **`recover --dry-run` warning code on incomplete catalog:** Added
   `LoomWarning::IncompleteCatalog` (`loom::warning::incomplete_catalog`)
   instead of misclassifying `catalog.sqlite` as `UnreadableJournal`.
4. **Warning propagation in `inspect_unpin` and `finish_error`:** Wrapped
   `unpin_artifact`, `recover_command`, and `ack_manual_recovery` with
   `run_with_collector` so `StartupRecoveryApplied` warnings land in
   `envelope.warnings`, and printed collected warnings to `stderr` on error in
   human mode.
5. **WAL-fallback guard & Windows UNC escaping:** Built `-wal` path via
   `OsString`, refused non-`NotFound` `fs::metadata` errors instead of failing
   open, and handled `\\?\UNC\` before `\\?\` in `escape_sqlite_uri_path`.
6. **`build_workspace_status` manifest validation & SQLite error propagation:**
   Passed `allow_http_for_tests = false` to `LoomManifest::load` and propagated
   SQLite errors via `OptionalExtension::optional()` + `Result` instead of
   turning errors into `false` / `0`.
7. **`discover_workspace` relative `--manifest` & `start_dir`:** Resolved
   `manifest_override` against canonicalized `start_dir` before checking
   `is_file()` (rejecting directories).
8. **`print_status_human` parity when `loom.toml` is missing/unreadable:**
   Always render `Manifest:` and `Lockfile:` lines independently, and guard
   `[stale in lockfile]` on `ws.manifest_status == ObservationStatus::Observed`.

### Should-Fix (5/5 resolved)
9. Eliminated double-open TOCTOU in `inspect_verify` (`verify_catalog_locked`),
   routed `verify_store` and `gc_three_tier(dry_run: true)` through
   `open_store_readonly`, and removed redundant retry in `open_catalog_for_read`.
10. Avoided creating empty stores on `Absent` in `inspect_gc` / `inspect_recover` /
    `inspect_unpin` apply paths.
11. Added `disk_reconciliation: Observation<DiskReconciliation>` to
    `GcInspectionReport` distinguishing catalog-referenced removals from orphan
    blobs on disk.
12. Boxed `StoreOpenState::Ready(Box<ReadOnlyStore>)` (`clippy::large_enum_variant`).
13. Expanded `tests/inspection_and_json.rs` with regressions covering every
    item above (28/28 tests + `cargo clippy --all-targets -- -D warnings` clean).
