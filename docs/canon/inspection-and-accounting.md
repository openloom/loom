# Read-Only Inspection, Tree Browsing, and Workspace Disk Accounting

*Authoritative present-tense reference for `open_store_readonly`,
`Observation<T>`, `WarningCollector`, versioned `--json` (`schema_version = 1`),
CLI exit codes, workspace discovery, `RetentionAnalysis`, multi-root "what-if"
cleanup previews, read-only tree browsing & comparison (`inspect`, `ls`,
`diff`), and offline manifest validation & JSON Schema (`config check|schema`)
(originating in [RFC 0005](../rfcs/0005-read-only-inspection-and-reports.md),
[RFC 0006](../rfcs/0006-workspace-disk-accounting-and-cleanup-previews.md), and
[RFC 0007](../rfcs/0007-browsing-and-comparing-artifact-trees.md), implemented
in `src/catalog.rs`, `src/diag.rs`, `src/error.rs`, `src/inspect.rs`,
`src/accounting.rs`, `src/tree_inspect.rs`, `src/config_cmd.rs`, `src/tui.rs`,
and `src/main.rs`).*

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
  applies consistently across `status`, `inspect`, `ls`, `diff`, `config check`,
  `lock`, `fetch`, `checkout`, and `pin`.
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
normalizes to `"status"`), `inspect`, `ls`, `diff`, `config check`,
`config schema`, `verify`, `gc`, `recover`, and `unpin` — both with and without
`--dry-run` (same report structs with `dry_run: bool`). Other mutators reject
`--json` with `loom::cli::json_unsupported` (exit `2`).

Every `--json` invocation emits one UTF-8 JSON object on `stdout`:
`{ schema_version, ok, command, data, warnings, error }`. When a preview or
validation finds a blocking condition (State 4 ambiguous recovery journal in
`recover --dry-run`, unreadable sync journal in `gc --dry-run`, or manifest /
`--frozen` errors in `config check`), `ok` is `false` while `data` still
carries the structured report alongside `error`.

| Exit Code | Meaning | `ErrorCategory` |
| --- | --- | --- |
| **`0`** | Success (including `loom diff` whether trees match or differ, `loom inspect lock:<name>` on an uncached root, and non-frozen `loom config check` on valid files with drift) | *(none)* |
| **`1`** | General, I/O, or incomplete store (`NotFound`, `NotCached`, `StoreIncomplete`, `Catalog`, `Io`, `Network`, `RecipeInvalid`, `DiffQuiescenceViolation`, …) | `general`, `io` |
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

## Read-Only Tree Browsing, Comparison, and Offline Config Validation

`src/tree_inspect.rs` and `src/config_cmd.rs` provide four strictly read-only,
zero-blob commands built on `open_store_readonly` and `discover_workspace`:

1. **Shared read-only reference resolution (`resolve_ref_readonly`,
    `resolve_subpath_readonly`):**
    - Resolves `pin:<name>`, `lock:<name>`, `snap_<ULID>`, `blake3:<hex>` /
      `b3:<hex>`, and unprefixed names without mutating `lockfile_roots` or
      `usage`, without fetching, and without enumerating external workspaces.
    - Bare names matching both a Tier 1 pin and a workspace lockfile entry with
      different `TreeDigest`s fail closed with `LoomError::AmbiguousRef`
      (`exit 2`). A broken `loom.toml` degrades gracefully to `LockfileOnly`
      when `loom.lock` is readable, and never blocks resolving unrelated Tier 1
      pins.
2. **Artifact inspection (`loom inspect <ref>[:<subpath>] [--manifest <path>] [--json]`):**
    - Reports identity, `cached: Observation<bool>`, active Tier 1 pins (with
      reasons and ages), advisory `UsageFreshness`, workspace/lockfile
      provenance, `PortabilityFacts` (cross-checked against `loom.lock` via
      `loom::warning::portability_facts_mismatch`), and catalog-indexed tree
      counts / `logical_bytes` / `distinct_chunk_bytes` / `chunk_profiles`.
    - Uncached root `lock:<name>` succeeds (`exit 0`) with partial lockfile
      metadata even when the store is `absent`; uncached subpaths and `ls`/`diff`
      fail with `LoomError::NotCached` (`loom::store::not_cached`, `exit 1`).
3. **Tree listing (`loom ls <ref>[:<subpath>] [-R|--recursive] [--max-depth <N>] [-l|--long] [--manifest <path>] [--json]`):**
    - Walks only the requested directory/subtree in canonical raw UTF-8 byte
      order (pre-order DFS under recursion, rejecting `--max-depth 0`), renders
      executable status honestly as `x` or `-`, and never reads `chunks/`.
4. **Merkle-folded & live-directory diff (`loom diff <left> <right> [--chunks] [--stat] [--manifest <path>] [--json]`):**
    - **Purely syntactic operand grammar (`DiffTarget::parse`, zero `Path::exists()`):**
      accepts explicit `path:<dir>` (verbatim remainder, no `:` splitting) plus
      unambiguous syntactic local paths (`.` / `..` / `./` / `../` / `/` / `\` /
      Windows `[A-Za-z]:\` or `[A-Za-z]:/` / any `/` or `\` before `:`),
      supporting stored-vs-stored, stored-vs-live, live-vs-stored, and
      live-vs-live (which never opens `~/.loom/store`).
    - **Stored-vs-stored:** folds identical directory `TreeDigest`s in $O(1)$
      (`folded_subtrees`), emits explicit `added`/`removed` changes for empty
      directories as well as files/symlinks, and computes exact FastCDC
      `ChunkDiffSummary` + per-file `--chunks` reuse (`reused_same_file`,
      `reused_other_file`, `new`) strictly from `catalog.sqlite` (zero `chunks/`
      reads; emits `loom::warning::mixed_chunk_profiles` when profile IDs
      differ).
    - **Live local directories (`build_live_tree_readonly_from`):** strips
      trailing root separators so root symlinks are rejected with `exit 2`,
      streams regular files through BLAKE3 in parallel via `rayon` with
      `O_NOFOLLOW` (Unix) / `FILE_FLAG_OPEN_REPARSE_POINT` (Windows) and
      handle-bound `executable` + pre/post `FileIdentity` quiescence checks
      (`LoomError::DiffQuiescenceViolation`, `exit 1`), normalizes Windows
      relative `\` symlinks before canonical validation, reports non-canonical
      entries (special files, non-UTF-8/invalid names, escaping/cyclic symlinks,
      excessive depth) as structured `non_canonical` diff items with
      `tree_digest = Observation::not_tested(...)`, distinguishes strict
      `identical` from Windows-safe `content_identical` +
      `executable_unobservable`, and runs pure in-memory FastCDC
      (`chunk_file_readonly`) only when `--chunks` is passed.
    - Always exits `0` on completed comparisons (`data.identical` /
      `data.content_identical` carry match status).
5. **Offline config validation & schema (`loom config check [--manifest <path>] [--frozen] [--json]`, `loom config schema [--target manifest|lock] [--json]`):**
    - Never opens `~/.loom/store` or touches the network. `config check`
      collects all manifest and lockfile diagnostics in a single pass, checks
      local `source.path` presence (emitting `loom::warning::missing_local_source`),
      and enforces `--frozen` (`exit 2`, `LoomError::LockfileDrift`).
    - `config schema` emits a self-contained JSON Schema Draft 2020-12 document
      directly to `stdout` (for Taplo / VS Code) or inside `JsonEnvelope` under
      `--json`.
