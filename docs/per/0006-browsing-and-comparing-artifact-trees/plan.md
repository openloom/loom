# PER 0006: Browsing and Comparing Artifact Trees (RFC 0007)

## Scope & Goals

Implements accepted **[RFC 0007: Browsing and Comparing Artifact Trees](../../rfcs/0007-browsing-and-comparing-artifact-trees.md)**
(`stage: accepted`) and wires live-directory verification into the standalone
dogfooding prototype `tools/wt-prep/`.

### 1. Errors, Warnings, Read-Only Resolution, & Pure In-Memory Chunking (`src/error.rs`, `src/diag.rs`, `src/chunker.rs`, `src/tree_inspect.rs`)
- Add additive diagnostic variants:
  - `LoomError::NotCached { artifact: String }` (`loom::store::not_cached`, exit `1`, `ErrorCategory::General`)
  - `LoomError::DiffQuiescenceViolation { path: PathBuf, detail: String }` (`loom::diff::quiescence_violation`, exit `1`, `ErrorCategory::General`)
  - `LoomWarning::MixedChunkProfiles`, `LoomWarning::PortabilityFactsMismatch`, `LoomWarning::MissingLocalSource`
  - Update `LoomError::JsonUnsupported` help text to include `inspect`, `ls`, `diff`, `config check`, and `config schema`.
- Add pure in-memory `chunk_file_readonly` in `src/chunker.rs` (zero writes to
  `BlobStore`, identical FastCDC v2020 baseline `128 / 512 / 2048 KiB` bounds).
- Implement strictly read-only `resolve_ref_readonly` and `resolve_subpath_readonly`
  on top of `open_store_readonly` and `discover_workspace` (never creating a
  store, never touching `lockfile_roots` or `usage`, never leaking unrelated
  workspaces, supporting uncached `lock:<name>` root inspection on `Absent` or
  `Ready` stores).
- Implement syntactic `DiffTarget::parse` accepting canonical `path:<dir>` plus
  unambiguous syntactic local paths (`./`, `../`, `/`, `\`, `.`, `..`, Windows
  `[A-Za-z]:\` / `[A-Za-z]:/`, and `/` or `\` appearing before `:`) with zero
  `Path::exists()` guessing.
- Implement shared read-only live-directory walker (`build_live_tree_readonly`)
  using `O_NOFOLLOW`, per-file pre/post `FileIdentity` quiescence verification,
  parallel `rayon` BLAKE3 streaming, honest cross-platform `executable_bits`
  observation (`Observation::not_tested` on `!cfg(unix)`), and structured
  `non_canonical` reporting (escaping/cyclic/absolute symlinks, special files,
  non-UTF-8 or invalid entry names, excessive depth) so full diffs complete in
  one pass with `tree_digest = Observation::not_tested(...)` when non-canonical
  entries exist.

### 2. Tree Browsing & Comparison Engine (`src/tree_inspect.rs`, `src/lib.rs`, `src/main.rs`)
- **`loom inspect <ref>[:<subpath>] [--manifest <path>] [--json]`:**
  - Root inspection: identity, `cached: Observation<bool>`, active Tier 1 pins
    (with reasons & timestamps), advisory `UsageFreshness`, workspace/lockfile
    provenance (recipe digest, source, pipeline, platforms, drift state),
    `PortabilityFacts` (cross-checked against `loom.lock` when cached), and
    catalog-indexed tree counts / `logical_bytes` / `distinct_chunk_bytes` /
    `chunk_profiles`. Graceful partial report (`exit 0`) for uncached
    `lock:<name>` even on an `Absent` store.
  - Subpath inspection: directory subtree, single file (with `ChunkMap`
    summary), or bare symlink (`resolve_symlink_in_tree`), decoding only along
    the requested path.
- **`loom ls <ref>[:<subpath>] [-R|--recursive] [--max-depth <N>] [-l|--long] [--manifest <path>] [--json]`:**
  - Bounded subtree walk in canonical raw UTF-8 byte order (pre-order DFS under
    recursion, `N == 0` rejected cleanly), honest `x` / `-` mode rendering,
    zero `chunks/` reads, single-entry subpath support.
- **`loom diff <left> <right> [--chunks] [--stat] [--manifest <path>] [--json]`:**
  - Stored-vs-stored: $O(1)$ Merkle subtree folding (`folded_subtrees`), exact
    two-pointer UTF-8 merge, catalog-indexed `ChunkDiffSummary` (zero `chunks/`
    reads, handling full snapshots, subtrees, bare `TreeDigest`s, and mixed
    chunk profiles with warning), and `--chunks` per-file `FileChunkDelta`
    (`reused_same_file`, `reused_other_file`, `new`).
  - Stored-vs-live, live-vs-stored, and live-vs-live (live-vs-live never opens
    `~/.loom/store`): `identical` vs. `content_identical`, `executable_unobservable`
    on Windows, structured `non_canonical` diff items, and opt-in `--chunks`
    running pure in-memory FastCDC only on `added` / `modified_content` live
    files.
  - Always exits `0` on completed diffs regardless of `identical`.

### 3. Offline Config Validation & Draft 2020-12 JSON Schema (`src/recipe.rs`, `src/tree_inspect.rs`, `src/main.rs`)
- **`loom config check [--manifest <path>] [--frozen] [--json]`:**
  - Purely offline (never opens `~/.loom/store`, never touches network).
  - Collects structured multi-diagnostic validation errors across `loom.toml`
    and sibling `loom.lock`, checks local `source = { path = "..." }` presence
    with `Observation<bool>` + `loom::warning::missing_local_source`, computes
    per-artifact lockfile drift parity, and enforces `--frozen` (`exit 2`,
    `LoomError::LockfileDrift`).
- **`loom config schema [--target manifest|lock] [--json]`:**
  - Emits self-contained JSON Schema Draft 2020-12 directly to `stdout`
    (without `--json`) or wrapped in `JsonEnvelope` (`--json`) for `manifest`
    (`loom.toml`) and `lock` (`loom.lock`), locked to `src/recipe.rs` via
    positive and negative fixture tests.

### 4. Dogfooding Integration (`tools/wt-prep/wt-prep.ts`, `tools/wt-prep/wt-prep.test.ts`, `tools/wt-prep/README.md`)
- Replace blind `non_empty_existing` refusal in `wt-prep` with read-only
  `loom diff lock:<name> path:<abs-dest> --stat --json`:
  - Clean existing directories (`identical` or Windows `content_identical` with
    `executable_bits.status === 'not_tested'`) classify as `already_hydrated`
    and are skipped cleanly as idempotent no-ops on `wt-prep hydrate`.
  - Dirty existing directories classify as `dirty_existing` and surface the
    exact changed / non-canonical paths from `loom diff` so `wt-prep` refuses
    to clobber with actionable diagnostics.

## Consequential Expectations
- **E1 (Strict Read-Only & Zero-Blob Guarantees):** `inspect`, `ls`, `diff`,
  and `config check|schema` never create `~/.loom/store`, never write `lock`,
  `usage`, or `lockfile_roots`, never read `chunks/` blobs (verified by
  deleting `chunks/` on a test store and running `inspect`, `ls`, and stored
  `diff --chunks`), and never touch `~/.loom/store` at all for live-vs-live
  `diff` or `config check|schema`.
- **E2 (Merkle Folding & Exact Chunk Accounting):** Comparing two stored trees
  sharing unchanged subtrees folds every identical subtree (`folded_subtrees > 0`)
  and computes exact `new_chunk_bytes` + `reused_chunk_bytes` + `removed_chunk_bytes`
  matching ground-truth `ChunkMap` sets, including cross-file chunk reuse.
- **E3 (Syntactic Operand Parsing & Non-Canonical Live Diffs):** `path:<dir>`
  and syntactic paths (`./`, `../`, `/`, `\`, `C:\`, `dir/sub`) resolve without
  `Path::exists()` heuristics; non-canonical entries (escaping symlinks,
  special files) produce `non_canonical` diff items with `identical: false`,
  `content_identical: false`, and `tree_digest.status == "not_tested"` while
  still reporting all other modified/added/removed files; racing files fail
  closed with exit `1`.
- **E4 (Offline Config Schema & Diagnostics Parity):** `loom config check`
  reports multiple manifest issues in one pass, enforces `--frozen` (`exit 2`),
  and `loom config schema` emits valid Draft 2020-12 JSON Schema that accepts
  valid manifests/lockfiles and rejects invalid ones consistently with
  `LoomManifest::load` / `LoomLock::load`.
- **E5 (End-to-End `wt-prep` Idempotency):** Running `wt-prep hydrate` twice on
  a cold Git worktree succeeds idempotently (second run skips clean artifacts
  via `loom diff`), while editing a file or dropping an untracked/escaping
  entry causes `wt-prep` to refuse cleanly with the exact dirty paths.
