# PER 0005 Review: Workspace Disk Accounting and Interactive Cleanup Previews (RFC 0006)

## Independent Reviewer
- **Reviewer:** Independent read-only `code-review` agent (`per-0005-reviewer`)
- **Scope:** Full diff implementing RFC 0006 (`Cargo.toml`, `src/meta.rs`,
  `src/catalog.rs`, `src/accounting.rs`, `src/tui.rs`, `src/inspect.rs`,
  `src/ops.rs`, `src/sync.rs`, `src/retention.rs`, `src/diag.rs`, `src/main.rs`,
  `src/wire.rs`, `tests/accounting_and_previews.rs`).

## Expectations Verified
- **E1 (Exact Set-Theoretic Invariants):** Verified across overlapping Tier 1
  pin, two Tier 2 workspaces, and Tier 3 cache:
  `shared_with_protected + shared_with_cache_only + exclusive == distinct_chunk_bytes`
  for every root; superadditive union drop `newly_unreachable({ws1, ws2}) == 84 KiB`
  vs. `16 KiB + 20 KiB`; exact disjoint incidence-matrix totals at both
  `max_columns = 6` and rolled-up `max_columns = 3`.
- **E2 (Schema v1->v2 & Selective `.meta` v1/v2 Round-Trip):** Verified
  zero-mutation read-only open on `user_version = 1`, additive writable
  migration to `SCHEMA_USER_VERSION = 2`, `META_VERSION_V1` emitted when no pin
  carries a reason vs. `META_VERSION_V2` when a reason is set, and
  `catalog rebuild` round-tripping pin reasons cleanly.
- **E3 (Unmounted Volume & Partial Staleness Safety):** Verified unmounted
  `/Volumes/...` lockfile roots classify as `retained_conservatively`
  (`Unreadable`) instead of `Stale`, and partial staleness on a live workspace
  surfaces `stale_artifact_count > 0`.
- **E4 (Strict Parity, `--what-if-drop`, & Non-TTY Guard):** Verified workspace
  drift states, `unpin --dry-run --json`, `gc --dry-run --what-if-drop --json`,
  and non-TTY refusal of `loom gc --interactive` (exit `2`, zero mutations).

## Findings Resolved Before Commit

### Must-Fix (3/3 resolved)
1. **`loom gc --dry-run` with unreadable sync journals:** Updated
   `run_three_tier_gc_locked` (dry-run only) and `inspect_gc_with_what_if` to
   preserve `GcInspectionReport` + `what_if_preview` +
   `blocked_by_unreadable_journals` and return exit code `2` alongside populated
   `data` (while real `loom gc` still refuses immediately before any deletion).
2. **`detect_volume_root` strict-ancestor guard:** Required at least one
   non-empty trailing path component after every POSIX (`/Volumes/<v>`,
   `/mnt/<v>`, `/media/<a>/<b>`, `/run/media/<a>/<b>`) and UNC/drive volume root
   so a deleted lockfile at `/media/<mount>/loom.lock` is never treated as its
   own unmounted volume.
3. **`loom gc --interactive` reserved & multi-pin unnamed pins:** Excluded
   `state != "active"` pins from TUI selection, deduplicated `loom unpin
   <snapshot_id>` commands, and warned explicitly when an unnamed snapshot-wide
   `loom unpin` would affect unselected sibling active pins.

### Should-Fix (5/5 resolved)
4. Moved `opts.reason` validation to the top of `sync_directory` (before store
   init or chunk writes) and passed `reserved_reason` into
   `Catalog::ensure_active_pin_for_sync` fallback `INSERT`.
5. Unified `--dry-run` + `--what-if-drop` under one held `ReadOnlyStore` /
   `LOCK_SH` and deduplicated `WarningCollector::snapshot_sorted()`.
6. Classified corrupt `loom.toml` + valid `loom.lock` as `LockfileOnly` (not
   `StaleInLockfile`) and preferred the registered `lockfile_roots.snapshot_id`
   in `build_workspace_status`.
7. Constructed `TerminalGuard` immediately after `enable_raw_mode()?` so raw
   mode is always restored if alternate-screen entry fails.
8. Added `per_0005_review_regressions_unreadable_journal_gc_volume_root_sync_reason_and_drift`
   to `tests/accounting_and_previews.rs` (32/32 tests + `cargo clippy
   --all-targets -- -D warnings` clean).
