# PER 0004: Read-Only Artifact and Store Inspection (RFC 0005)

## Scope & Goals

Implements accepted **[RFC 0005: Read-Only Artifact and Store Inspection](../../rfcs/0005-read-only-inspection-and-reports.md)**
(`stage: accepted`), establishing the shared non-creating read path,
structured observation and warning model, upward workspace discovery, strict
human/`--json` visibility parity, versioned `--json` envelope
(`schema_version = 1`), and four-value CLI exit-code table (`0`/`1`/`2`/`3`)
across `status`, `verify`, `gc`, `recover`, and `unpin`.

### 1. Typed Store-Open & Error Foundation (`src/error.rs`, `src/catalog.rs`, `src/ops.rs`)
- Split store-open failures out of `LoomError::Catalog(String)` into typed
  variants:
  - `LoomError::StoreIncomplete` (`loom::store::incomplete`) -> exit `1`
  - `LoomError::StoreSchemaTooNew` (`loom::store::schema_too_new`) -> exit `2`
  - `LoomError::StoreReadOnlyWal` (`loom::store::readonly_wal`) -> exit `2`
  - `LoomError::JsonUnsupported` (`loom::cli::json_unsupported`) -> exit `2`
- Implement `LoomError::exit_code(&self) -> u8` and
  `LoomError::to_error_detail(&self) -> ErrorDetail` in `src/error.rs` as the
  single source of truth for both human mode and `--json` mode.
- Implement `StoreOpenState`, `CatalogReadMode`, `ReadOnlyStore`, and
  `open_store_readonly(paths)` in `src/catalog.rs` upholding all six
  non-creating and WAL-consistency invariants.
- Route `src/ops.rs:open_catalog_for_read` through `open_store_readonly` on
  read-only fallback so `loom checkout` never silently serves pre-WAL rows via
  `?immutable=1`.

### 2. Serializable Warnings & Parallel-Safe Capture (`src/diag.rs`)
- Add `Serialize` for `LoomWarning` with stable `loom::warning::*` codes,
  plain-language `message`, and structured variant fields.
- Add `WarningCollector` (`Mutex<Vec<LoomWarning>>` + deterministic sorting)
  and `InspectionOutcome<T>` so inspection functions accept an explicit
  `&WarningCollector` with compile-time `rayon` safety while keeping
  `with_warning_sink` for legacy/mutator paths.

### 3. Upward Workspace Discovery (`src/recipe.rs`)
- Add `WorkspaceLocation` and `discover_workspace(override_manifest, start_dir)`
  walking upward from CWD to the nearest enclosing `loom.toml` or `loom.lock`
  and stopping after inspecting a directory containing `.git` (file or folder).
- Route `LoomManifest::resolve_manifest_path` through the same discovery helper
  so `status`, `lock`, `fetch`, `checkout`, and `pin` resolve workspaces
  identically from subdirectories.

### 4. Inspection Engine & Versioned `--json` (`src/inspect.rs`, `src/main.rs`)
- Define `ObservationStatus`, `ObservationSource`, `Observation<T>`,
  `JsonEnvelope<T>` (`schema_version = 1`), and `StoreSummary`.
- Implement scoped `inspect_status` (`workspace` / `store_summary` / `global`)
  with strict human/`--json` visibility parity and Tier A/B/C bounded query
  discipline (`catalog_chunk_bytes` from `map_chunks`, `disk_chunk_bytes`
  `skipped` unless `--reconcile-disk` is requested).
- Implement `inspect_verify`, `inspect_gc`, `inspect_recover`, and
  `inspect_unpin` (supporting both `--dry-run` and apply with `dry_run: bool`,
  including `recover --dry-run` inspecting `journal/` on incomplete catalogs
  and emitting populated `data` + `error` + exit `3` on State 4 journals).
- Wire global `--json` in `src/main.rs` across `status` (and alias `cache`),
  `verify`, `gc`, `recover`, and `unpin`; suppress the `stderr` warning handler
  in `--json` mode; return exact `ExitCode` (`0`/`1`/`2`/`3`).

### 5. Empirical Scale Check & Integration Suite
- Add `tests/inspection_and_json.rs` verifying every `StoreOpenState`,
  non-creating invariant, upward discovery stopping at `.git`, workspace
  visibility parity, Tier A/B/C disk observation behavior, and all 4 exit codes
  in human and `--json` modes.
- Benchmark Tier A workspace status and Tier B global status on a synthetic
  500-snapshot / 200,000-chunk SQLite catalog (the RFC 0005 Stage 2 latency
  check) and record the measured timings in `review.md`.

## Consequential Expectations
- **E1 (Zero-Mutation Reads):** Running `status`, `status --all`,
  `gc --dry-run`, `recover --dry-run`, `unpin --dry-run`, and `verify` against
  an absent store path creates zero directories or files (`!paths.root.exists()`).
- **E2 (Typed Store Classification):** Every `StoreOpenState` variant
  (`Absent`, `IncompleteMissingCatalog`, `UninitializedSchema`,
  `NewerSchemaVersion`, `ReadOnlyUncheckpointedWal`, `Ready(LiveWal |
  ImmutableNoWal)`) maps to the exact RFC 0005 `store.state`, `state_detail`,
  `error.code`, and exit code (`0`/`1`/`2`).
- **E3 (Strict Visibility Parity & Bounded Queries):** In workspace scope and
  outside-workspace `store_summary` scope, neither human output nor `--json`
  exposes unrelated repo paths, pin names, or unrelated unreadable lockfile
  warnings; default `status` never walks `chunks/` on disk (`disk_chunk_bytes`
  is `skipped`).
- **E4 (Uniform Envelope & Exit Codes):** Every supported `--json` invocation
  writes exactly one valid JSON document (`schema_version = 1`) to `stdout`
  with empty `stderr`, on both `ok: true` and `ok: false` (including exit `3`
  with partial `data.journals` on State 4 recovery), while unsupported commands
  exit `2` with `loom::cli::json_unsupported`.
- **E5 (Tier A Latency < 100 ms at Scale):** On a synthetic 500-snapshot /
  200,000-chunk catalog, Tier A workspace status completes well under 100 ms
  without needing an extra index (or, if it exceeds 100 ms, we add a targeted
  rebuildable index and re-verify).
