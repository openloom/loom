# PER 0005: Workspace Disk Accounting and Interactive Cleanup Previews (RFC 0006)

## Scope & Goals

Implements accepted **[RFC 0006: Workspace Disk Accounting and Interactive Cleanup Previews](../../rfcs/0006-workspace-disk-accounting-and-cleanup-previews.md)**
(`stage: accepted`) on top of PER 0004's RFC 0005 foundation.

### 1. Schema v2 & Selective `.meta` v2 (`src/meta.rs`, `src/catalog.rs`, `src/ops.rs`, `src/sync.rs`)
- Bump `SCHEMA_USER_VERSION` from `1` to `2` with additive migration on
  writable open (`ALTER TABLE pins ADD COLUMN reason TEXT; ALTER TABLE
  lockfile_roots ADD COLUMN volume_root TEXT; PRAGMA user_version = 2;`) while
  read-only open accepts both v1 and v2 without mutating disk.
- Extend `MetaPin` with `reason: Option<String>` and add `META_VERSION_V2 = 2`:
  decode supports both v1 and v2; encode writes v1 when all pins have
  `reason == None` and v2 only when any pin carries a reason.
- Add `--reason <text>` to `loom pin`, `loom ingest --name`, and `loom sync
  --name` (trimmed UTF-8, `1..=512` bytes, no control characters; rejected
  without `--name` on `ingest`/`sync`).
- Record `volume_root` on `lockfile_roots` (plus mount-prefix fallback for
  migrated v1 rows) so `ENOENT` on an unmounted external volume classifies as
  `Unreadable { reason: "volume not mounted" }` instead of `Stale`.

### 2. Shared Set-Theoretic Core (`src/accounting.rs`)
- Implement `RetentionAnalysis::load` (non-creating, catalog-indexed by default,
  optional `scan_unreferenced_blobs`, preserving partial workspace staleness
  `stale_artifact_count`, unreadable lockfiles, and unreadable journals).
- Exact five-quantity `ChunkPartition` (`logical_bytes`, `distinct_chunk_bytes`,
  `shared_with_protected_bytes`, `shared_with_cache_only_bytes`,
  `exclusive_bytes`) with zero fractional splitting and exact sum invariant.
- In-memory `preview_drop(selected_roots, prune_cache) -> CleanupPreview`
  implementing exact union drop `newly_eligible(S)` (`newly_unreachable_bytes`,
  `newly_demoted_to_cache_bytes`, `still_protected_bytes`,
  `blocking_protected_roots`, `blocked_by_unreadable_journals`).
- Deterministic `incidence_matrix(focus, max_columns)` (default cap `6`:
  current workspace, top protected roots, `other protected (k)`, `cache`) with
  mutually disjoint bitmask rows summing to the exact catalog store total.
- Advisory `UsageFreshness` surfaced strictly as `last recorded checkout` /
  `never recorded`.

### 3. CLI, `--json`, and Read-Only Interactive Selector (`src/inspect.rs`, `src/tui.rs`, `src/main.rs`)
- Workspace-first `loom status` with all 7 three-way drift states (`synced`,
  `unregistered`, `not_cached`, `lockfile_drifted`, `unlocked`,
  `stale_in_lockfile`, `lockfile_only`), workspace `ChunkPartition` respecting
  strict human/`--json` privacy parity (`other_protected_holder_count`), and
  explicit OS block / CoW extent caveat.
- `loom status --all [--max-columns <N>] [--no-truncate] [--scan-blobs]` with
  Tier 1 pin reasons & ages, Tier 2 live/unreadable/partial-staleness rows,
  Tier 3 Band A/B summary, Attention banner, and disjoint incidence matrix.
- Enriched `loom unpin <target> [--dry-run] [--json]` with exact chunk impact
  and remaining protected holders.
- `loom gc --dry-run [--what-if-drop <root>...] [--prune-cache] [--json]`
  evaluating multi-root union drops non-interactively for humans and agents.
- Opt-in read-only `loom gc --interactive` (`-i`) terminal selector using
  `crossterm` (refusing non-TTY, never mutating files, printing copyable
  commands on `Enter`).

## Consequential Expectations
- **E1 (Exact Set-Theoretic Invariants):** For every protected root,
  `shared_with_protected + shared_with_cache_only + exclusive == distinct_chunk_bytes`;
  for every incidence matrix regardless of `max_columns`,
  `sum(rows.chunk_bytes) == total_catalog_chunk_bytes`; and for shared roots
  `A, B`, `newly_unreachable({A, B}) > newly_unreachable({A}) + newly_unreachable({B})`.
- **E2 (Schema v1→v2 & Selective `.meta` v1/v2 Round-Trip):** Read-only opens
  of v1 catalogs succeed with zero mutations; writable opens migrate cleanly to
  v2; snapshots without pin reasons emit `META_VERSION_V1`, snapshots with pin
  reasons emit `META_VERSION_V2`, and `loom catalog rebuild` preserves reasons.
- **E3 (Unmounted Volume & Partial Staleness Safety):** Unmounted volume roots
  classify as `Unreadable` rather than `Stale`; partial staleness on a live
  lockfile surfaces `stale_artifact_count > 0` instead of being hidden.
- **E4 (Strict Parity, `--what-if-drop`, & Non-TTY Guard):** Workspace `loom
  status` never leaks unrelated paths/pins in human or `--json`; `loom gc
  --dry-run --what-if-drop` works identically in human & `--json`; `loom gc
  --interactive` refuses cleanly without a TTY and never modifies the store.
