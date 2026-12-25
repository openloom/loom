# Read-Only Inspection, Structured Reports, and Workspace Disk Accounting

*Authoritative present-tense reference for `open_store_readonly`,
`Observation<T>`, `WarningCollector`, versioned `--json` (`schema_version = 1`),
CLI exit codes, workspace discovery, `RetentionAnalysis`, and multi-root
"what-if" cleanup previews (originating in
[RFC 0005](../rfcs/0005-read-only-inspection-and-reports.md) and
[RFC 0006](../rfcs/0006-workspace-disk-accounting-and-cleanup-previews.md),
implemented in `src/catalog.rs`, `src/diag.rs`, `src/error.rs`,
`src/inspect.rs`, `src/accounting.rs`, `src/tui.rs`, and `src/main.rs`).*

## Non-Creating Store Classification (`StoreOpenState`)

All pure inspection and dry-run paths open the store through
`open_store_readonly(paths)` in `src/catalog.rs`:

- **Zero filesystem mutations:** Never calls `create_dir`, `create_dir_all`,
  `OpenOptions::create(true)`, or `Catalog::open_writable`. Acquires `LOCK_SH`
  only if `lock` already exists (`try_acquire_shared_existing`) and never runs
  startup sync recovery.
- **WAL-consistent read preference:** Opens `catalog.sqlite` with
  `SQLITE_OPEN_READ_ONLY` (`CatalogReadMode::LiveWal`) so committed WAL frames
  remain visible. Falls back to `file:<escaped>?immutable=1`
  (`CatalogReadMode::ImmutableNoWal`) only on SQLite `ReadOnly`/`CannotOpen`
  errors **after** verifying via `OsString` `-wal` path construction that no
  non-empty `catalog.sqlite-wal` file exists (and failing closed on non-`NotFound`
  metadata errors).
- **Six exhaustive states:**

| `StoreOpenState` variant | JSON `store.state` | JSON `store.state_detail` |
| --- | --- | --- |
| `Absent` | `"absent"` | `null` |
| `IncompleteMissingCatalog` | `"incomplete"` | `"missing_catalog"` |
| `UninitializedSchema` | `"incomplete"` | `"uninitialized_schema"` |
| `NewerSchemaVersion` | `"incompatible"` | `"newer_schema_version"` |
| `ReadOnlyUncheckpointedWal` | `"incompatible"` | `"readonly_uncheckpointed_wal"` |
| `Ready(Box<ReadOnlyStore>)` | `"ready"` | `null` |

`loom status` and `loom gc --dry-run` succeed (`exit 0`) on `Absent`;
`loom recover --dry-run` succeeds (`exit 0`) on `Absent` and still inspects
`journal/*.loom-journal` on `Incomplete*` (emitting `loom::warning::incomplete_catalog`);
`loom verify` fails on `Absent` with `loom::store::not_found` (`exit 1`).

## Observation Status and Parallel-Safe Warnings

- **Explicit uncertainty (`Observation<T>`):** Reports distinguish
  `observed`, `estimated`, `unreadable`, `skipped`, and `not_tested` alongside
  optional `source` (`catalog_index`, `disk_walk`, `lockfile`, `manifest`,
  `journal`) and `reason`, never substituting `0` or `false` for unread or
  untested data.
- **Deterministic warnings (`src/diag.rs`):** Library inspection functions accept
  an explicit `&WarningCollector` (`Mutex<Vec<LoomWarning>>`, sorted and
  deduplicated on read) and return `InspectionOutcome<T>`. Every `LoomWarning`
  serializes with a stable `loom::warning::*` code, plain-language `message`,
  and structured fields. In `--json` mode, no default `stderr` warning handler
  is installed so `stderr` stays empty and all warnings land in `warnings[]`.

## Upward Workspace Discovery and Strict Visibility Parity

- **Upward discovery (`discover_workspace` in `src/recipe.rs`):** When
  `--manifest <path>` is omitted, Loom walks upward from CWD to the nearest
  enclosing `loom.toml` or `loom.lock`, stopping after inspecting any directory
  containing `.git` (directory or regular file for Git worktrees). This rule
  applies consistently across `status`, `lock`, `fetch`, `checkout`, and `pin`.
- **Three status scopes with strict human/`--json` parity:**
  1. `workspace` — active enclosing `loom.toml` / `loom.lock` (default inside a
     project). Never reads unrelated `loom.lock` files on disk and never names
     external repositories, pin names, or unrelated journals.
  2. `store_summary` — outside any workspace without `--all`. Shows store state,
     aggregate tier totals, and attention counts with a hint to pass `--all`,
     without enumerating external paths or pin names.
  3. `global` — explicit `loom status --all`. Shows all Tier 1 pins (with
     optional reasons and ages), Tier 2 workspaces (live, unreadable, stale,
     partial `stale_artifact_count`), Tier 3 Band A/B cache entries, attention
     items, and the disjoint chunk-set incidence matrix.

## Versioned `--json` Envelope and CLI Exit Codes

Global `--json` (`schema_version = 1`) is supported on `status` (`cache`
normalizes to `"status"`), `verify`, `gc`, `recover`, and `unpin` — both with
and without `--dry-run` (same report structs with `dry_run: bool`). Other
mutators reject `--json` with `loom::cli::json_unsupported` (exit `2`).

Every `--json` invocation emits one UTF-8 JSON object on `stdout`:
`{ schema_version, ok, command, data, warnings, error }`. When a preview finds
a blocking condition (State 4 ambiguous recovery journal in `recover --dry-run`
or unreadable sync journal in `gc --dry-run`), `ok` is `false` while `data`
still carries the structured preview alongside `error`.

| Exit Code | Meaning | `ErrorCategory` |
| --- | --- | --- |
| **`0`** | Success | *(none)* |
| **`1`** | General, I/O, or incomplete store (`NotFound`, `StoreIncomplete`, `Catalog`, `Io`, `Network`, `RecipeInvalid`, …) | `general`, `io` |
| **`2`** | Policy, integrity, or compatibility refusal (`LockfileDrift`, `OfflineMiss`, `AmbiguousRef`, `DigestMismatch`, `BlobNotFound`, `CatalogIntegrity`, `StoreSchemaTooNew`, `StoreReadOnlyWal`, `SyncPrecondition`, `JsonUnsupported`, …) | `policy_refusal`, `integrity`, `compatibility` |
| **`3`** | Ambiguous sync recovery (State 4) | `ambiguous_recovery` |

## Bounded Query Discipline

- **Tier A (workspace-bounded):** `loom status` inside a workspace queries only
  that workspace's snapshots and chunks via SQLite indexes (`idx_map_chunks_chunk`,
  `idx_snapshot_maps_map`) — never walking `chunks/` or reading unrelated
  lockfiles (measured at `4 ms` on a 500-snapshot / 200,000-chunk catalog).
- **Tier B (global catalog):** `loom status --all` computes `catalog_chunk_bytes`
  from `map_chunks` in SQLite and marks `disk_chunk_bytes` as `skipped`.
- **Tier C (full-disk reconciliation):** `loom verify`, `loom gc`, `loom gc
  --dry-run`, and opt-in `loom status --all --reconcile-disk` (`--scan-blobs`)
  enumerate `chunks/` on disk to observe physical totals and orphan blobs.

## Set-Theoretic Disk Accounting (`RetentionAnalysis`)

`src/accounting.rs` builds an in-memory root-to-chunk incidence graph over
$R = R_1 \cup R_2 \cup R_3$ from `catalog.sqlite` with zero fractional
attribution:

1. **Five-quantity vocabulary (`ChunkPartition`):**
   - `logical_bytes` (*files if checked out*),
   - `distinct_chunk_bytes` (*distinct stored chunks*),
   - strict disjoint three-way partition by strongest other holder:
     `shared_with_protected_bytes` + `shared_with_cache_only_bytes` +
     `exclusive_bytes == distinct_chunk_bytes`,
   - exact multi-root union evaluation `preview_drop(S, prune_cache) ->
     CleanupPreview` (`newly_unreachable_bytes`, `newly_demoted_to_cache_bytes`,
     `still_protected_bytes`, `blocking_protected_roots`,
     `blocked_by_unreadable_journals`),
   - explicit OS block & CoW extent caveat on every accounting summary.
2. **Seven-state workspace drift (`ArtifactDriftState`):** `synced`,
   `unregistered`, `not_cached`, `lockfile_drifted`, `unlocked`,
   `stale_in_lockfile`, and `lockfile_only`.
3. **Disjoint incidence matrix (`incidence_matrix`):** Capped at `6` columns by
   default (`--max-columns <N>`, `--no-truncate`): current workspace first (if
   present), top protected roots by overlap/distinct bytes, `other (k)` rollup,
   and `cache` rollup. Every catalog-indexed chunk appears in exactly one row,
   so rows always sum to `catalog_chunk_bytes`.
4. **Non-destructive cleanup previews anchored on `loom gc` and `loom unpin`:**
   - `loom unpin <target> --dry-run` reports pin reason, sibling active pin
     count, and exact `CleanupPreview` impact.
   - `loom gc --dry-run --what-if-drop <root>... [--prune-cache]` evaluates
     multi-root unions non-interactively in both human and `--json` modes.
   - `loom gc --interactive` (`-i`) launches a read-only `crossterm` selector
     (refusing non-TTY stdin/stdout with exit `2`, hiding `reserved` sync pins,
     never modifying files, and printing copyable realization steps on `Enter`).
5. **Truthful retention context:** Optional `--reason <text>` on `pin`, `ingest
   --name`, and `sync --name` (trimmed UTF-8, `1..=512` bytes, no control chars);
   advisory `usage.last_used_at` displayed strictly as `last recorded checkout` /
   `never recorded` (never `"unused"`, never auto-expiring Tier 1/2); and
   `lockfile_roots.volume_root` + strict-ancestor `detect_volume_root` so
   unmounted external drives retain conservatively as `Unreadable` instead of
   `Stale`.
