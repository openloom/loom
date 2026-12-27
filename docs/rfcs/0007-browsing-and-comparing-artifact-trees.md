---
stage: available
axioms:
  - logical-identity-over-physical-layout
  - inspection-preserves-state
  - shared-legible-truth
---

# RFC 0007: Browsing and Comparing Artifact Trees

## Summary

Add four strictly read-only inspection and authoring commands — `loom inspect
<ref>[:<subpath>]`, `loom ls <ref>[:<subpath>]`, `loom diff <left> <right>`,
and `loom config check|schema` — built on Loom's non-creating catalog path
(`open_store_readonly`), canonical per-directory Merkle `Tree` objects,
`ChunkMap` indexes, `Observation<T>` uncertainty model, and versioned `--json`
envelope (`schema_version = 1`). Together they let developers, editors,
worktree hydrators, and coding agents examine stored artifacts without
materializing them to disk, compare two stored trees with Merkle subtree
folding and FastCDC chunk-reuse accounting, compare a stored reference against
a live local directory without mutating the store or the checkout, and validate
`loom.toml` / `loom.lock` offline against a canonical JSON Schema.

## Motivation

Two routine workflows break down today because Loom can report *whether* an
artifact is cached (`loom status`) and *materialize* it to disk (`loom
checkout`), but cannot look *inside* an artifact tree or tell what changed
without writing files.

### Scenario 1: Auditing an SDK upgrade before checking it out

A developer and a coding agent are updating `llvm-sdk` in `/work/compiler-next`
from a pinned baseline (`pin:llvm-18`) to a newly locked version (`lock:llvm`
pointing at LLVM 19, `3.8 GiB` unpacked). Before materializing `3.8 GiB` onto
disk or committing `loom.lock`, they need to answer four questions:

1. **Identity and provenance:** What exact `TreeDigest`, source URL, recipe
   pipeline, declared `platforms`, and `PortabilityFacts` back `lock:llvm` —
   even if `lock:llvm` has not been fetched into `~/.loom/store/v1/` yet?
2. **Directory structure:** Does `lock:llvm:lib/clang/19/include` contain the
   expected headers, and is `lock:llvm:bin/clang` marked executable?
3. **Logical and physical delta:** Which files were added, removed, modified,
   or had only their executable bit or symlink target changed between
   `pin:llvm-18` and `lock:llvm`, and how many *new* FastCDC chunk bytes did a
   `120 MiB` binary update actually introduce?
4. **Manifest validity:** When authoring a new `[artifacts.sysroot]` entry in
   `loom.toml`, are the field names, identifier syntax, and transform phase
   order (`gunzip -> untar -> strip_prefix -> subpath`) valid offline before
   running `loom lock` against a remote archive?

Today, answering (1)–(3) forces checking out both trees into temporary
directories (`loom checkout`) and running external `ls` / `diff` — wasting
gigabytes of I/O and still losing FastCDC chunk-reuse visibility. Answering (4)
requires running `loom lock` or guessing field rules from documentation because
Loom ships neither an offline validator nor a machine-readable schema for
editors.

### Scenario 2: Idempotent re-hydration in live dogfooding (`tools/wt-prep`)

Building the standalone cold Git worktree hydrator `tools/wt-prep/wt-prep.ts`
against Stage 3 Loom (`0001`–`0006`) exposed a second, sharper gap.

`wt-prep` maps locked artifacts (`"llvm": ".tools/llvm"`, `"fixtures":
"tests/fixtures/corpus"`) into fresh Git worktrees using `loom status --json`
and `loom checkout --offline --frozen`. On a cold worktree, `loom status
--json` gives `wt-prep` everything it needs cleanly (`store.state`,
`drift_state`, `cached.value`, `locked_tree_digest`).

The friction appears immediately on **re-runs** (retrying a delegated job,
resuming an existing worktree, or verifying a workspace after an agent session):
once `.tools/llvm` exists and is non-empty (`non_empty_existing`), `loom
checkout` refuses to overwrite it (`LoomError::TargetExists`), and `wt-prep`
must also refuse blindly because it cannot tell the difference between:

- **Clean match:** `.tools/llvm` already matches `locked_tree_digest` byte for
  byte, so re-hydration can safely skip it as an idempotent no-op.
- **Dirty local edits:** a developer or agent patched a header or dropped an
  untracked file inside `.tools/llvm`, so `wt-prep` must refuse to clobber and
  explain *which* paths differ.

The Stage 0 idea note originally deferred comparing a stored tree against a
live working directory. Inspecting the shipped codebase shows two things that
overturn that deferral:

1. `src/sync.rs` **already** contains a private `compute_tree_digest_readonly`
   helper that walks a live local directory without writing to the store and
   computes its canonical RFC 0001 `TreeDigest`.
2. Real dogfooding (`tools/wt-prep/README.md`) hit the stored-vs-live gap on
   day one. Solving stored-vs-stored diff while leaving `wt-prep` unable to
   verify an already-populated `.tools/llvm` directory would leave the primary
   dogfooding consumer blocked.

### Grounding gaps in the current codebase

Inspecting `src/` reveals four specific gaps that this RFC addresses directly:

- **No read-only reference resolver.** `resolve_checkout_ref_with_autofetch` in
  `src/ops.rs` acquires a creating `LOCK_SH`, runs startup sync recovery, calls
  `cat.upsert_lockfile_root_durable(...)` (a catalog write), and fetches on
  cache miss. `resolve_local_ref` and `resolve_subpath` are private to
  `src/ops.rs` and do not handle `lock:<name>` or `StoreOpenState::Absent`.
- **No tree inspection, listing, or diff engine.** `Catalog::get_tree`,
  `Catalog::get_chunk_map`, `Catalog::lookup_snapshot_map`,
  `Catalog::lookup_chunk_map_any_profile`, `tree_edges`, `snapshot_maps`, and
  `map_chunks` already hold every byte needed for read-only tree browsing and
  chunk-level diffs, and `check_directory_portability` (`src/wire.rs`) already
  computes directory portability facts, yet none of them are exposed through
  `src/inspect.rs` or `src/main.rs`.
- **Private live-tree hasher with sync-specific assumptions.**
  `compute_tree_digest_readonly` in `src/sync.rs` is private, lacks mid-read
  quiescence detection, enforces `loom sync`'s host-metadata policy
  (`check_host_metadata`), and silently returns `executable = false` on Windows
  via `unix_executable_flag` (`src/ops.rs`), which would report false mode
  diffs on Windows checkouts unless paired with `ObservationStatus`.
- **No offline manifest validator or emitted JSON Schema.** `LoomManifest::load`
  and `LoomLock` in `src/recipe.rs` enforce a strict closed schema
  (`deny_unknown_fields`, transform phase order, identifier grammar), but no
  CLI command runs validation offline or emits a JSON Schema for editors and
  agents.

Three constitutional axioms govern this design:
`ax:logical-identity-over-physical-layout` (diffs and listings center on
canonical `Tree` identity while reporting FastCDC chunk reuse honestly as a
physical-layer view), `ax:inspection-preserves-state` (none of these commands
ever create a store, write a lock, fetch over the network, update `usage` or
`lockfile_roots`, or touch a working directory), and `ax:shared-legible-truth`
(humans, editors, and agents read the same typed Rust reports with explicit
`ObservationStatus` for uncached trees, skipped chunk scans, and unobservable
host metadata).

## Guide-Level Explanation

### The Mental Model

Every command in this RFC treats a stored Loom artifact as an immutable,
per-directory Merkle DAG already indexed in `catalog.sqlite`:

- **Inspecting (`loom inspect`)** answers *"what is this reference, where did
  it come from, is it portable, and how big is it?"* — gracefully falling back
  to `loom.lock` metadata when a locked artifact is not cached locally.
- **Listing (`loom ls`)** walks only the requested directory or subtree in
  canonical raw UTF-8 order without decoding sibling `Tree` objects or reading
  any blob from `chunks/`.
- **Comparing (`loom diff`)** compares two trees `<left>` and `<right>`:
  - When both sides are **stored references**, identical directory
    `TreeDigest`s are folded in $O(1)$ without even decoding unchanged
    subtrees, and changed files report both logical byte deltas and exact
    FastCDC chunk reuse straight from `ChunkMap` rows in `catalog.sqlite`.
  - When either side is a **live local directory** (`path:<dir>` or an
    unambiguous syntactic path such as `./.tools/llvm`, `../other`, `/abs/dir`,
    or `C:\work\llvm`), Loom walks and streams BLAKE3 digests read-only without
    touching `~/.loom/store` or `<dir>`, reports non-canonical live entries
    (escaping symlinks, special files, non-UTF-8 names) as structured
    `non_canonical` diff items rather than aborting on the first hit, surfaces
    Windows POSIX-mode observability honestly via `ObservationStatus`, and only
    runs in-memory FastCDC chunking when `--chunks` is explicitly requested.
- **Checking configuration (`loom config check` and `loom config schema`)**
  validates `loom.toml` (and any sibling `loom.lock`) purely offline without
  requiring a store, and emits the canonical JSON Schema for editors and
  agents.

### Walkthrough 1: Inspecting a cached pin and an uncached lockfile artifact

Inside `/work/compiler-next`, `lock:llvm` is cached locally while
`lock:wasm-sysroot` is locked in `loom.lock` but not yet fetched.

```console
$ loom inspect lock:llvm
Reference:          lock:llvm (workspace: /work/compiler-next)
Tree digest:        blake3:4b10f8c3a901e4d27c6b8f0123456789abcdef0123456789abcdef0123459a72
Cached locally:     yes (snapshot snap_01JFK7Q8R2A9M4T6V8W0X2Y4Z6, origin: remote_recipe)
Workspace drift:    synced
Tier 1 pins:        llvm-19-rc ("validated for Q1 compiler branch", pinned 3d ago)
Last checkout:      2h ago (advisory)

Recipe & Source (from loom.lock):
  Recipe digest:    blake3:9c21...80ef
  Source:           https://releases.example.org/llvm-19.1.0-macos-arm64.tar.zst (612.40 MiB)
  Pipeline:         unzstd -> untar -> strip_prefix("llvm-19.1.0")
  Platforms:        linux, macos, windows
  Portability:      windows_invalid_names=false, case_collisions=false,
                    unicode_normalization_collisions=false, has_symlinks=true

Tree Accounting (observed from catalog):
  Entries:          14,820 files (412 executable, 18 empty), 1,204 dirs, 64 symlinks
  Files if checked out:   3.82 GiB
  Distinct stored chunks: 3.41 GiB (chunk profile 1)
```

Now inspect `lock:wasm-sysroot` before fetching it (or on a fresh CI runner
whose store is `absent`):

```console
$ loom inspect lock:wasm-sysroot
Reference:          lock:wasm-sysroot (workspace: /work/compiler-next)
Tree digest:        blake3:77e1a09c5f2b3d4e8a1092c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f607
Cached locally:     no (run `loom fetch --artifact wasm-sysroot` to populate)
Workspace drift:    not cached

Recipe & Source (from loom.lock):
  Recipe digest:    blake3:31ab...4412
  Source:           https://releases.example.org/wasi-sysroot-24.tar.gz (18.40 MiB)
  Pipeline:         gunzip -> untar -> strip_prefix("wasi-sysroot")
  Platforms:        linux, macos, windows
  Portability:      windows_invalid_names=false, case_collisions=false,
                    unicode_normalization_collisions=false, has_symlinks=false

Tree Accounting:    skipped (artifact tree is not cached in local store)
```

Exit code is `0` in both cases. Nothing was fetched and no store files were
created. Passing a subpath (`loom inspect lock:llvm:bin/clang`) inspects only
that single file's digest, executable bit, size, and `ChunkMap` summary without
decoding any sibling directories.

### Walkthrough 2: Browsing a subtree with `loom ls`

Listing `lock:llvm:bin` decodes only the root `Tree` and `bin/`'s `Tree` in
`catalog.sqlite` — never touching `lib/`, `include/`, or `chunks/`:

```console
$ loom ls -l lock:llvm:bin
file    x      98.42 MiB  blake3:8a12f0c4...  clang-19
symlink -              -  -> clang-19         clang
symlink -              -  -> clang-19         clang++
file    x      41.18 MiB  blake3:2c99e71b...  lld
```

Notice two intentional details:

1. Entries are listed in canonical raw UTF-8 byte order (identical on Linux,
   macOS, and Windows).
2. Executable status is rendered honestly as `x` or `-`, never fabricated as
   `rwxr-xr-x` / `rw-r--r--`, because Loom's wire format stores only the single
   portable executable bit (`ax:logical-identity-over-physical-layout`).

Pass `--recursive` (optionally bounded by `--max-depth 2`) to walk downward, or
`--json` to receive full 64-hex digests and structured entry records.

### Walkthrough 3: Comparing two stored artifacts with Merkle folding and chunk reuse

Compare `pin:llvm-18` against `lock:llvm`:

```console
$ loom diff pin:llvm-18 lock:llvm --stat
Comparing pin:llvm-18 -> lock:llvm
  Left:   blake3:1f09...a312 (snap_01JDT...)
  Right:  blake3:4b10...9a72 (snap_01JFK...)
  Merkle folding: skipped 1,012 unchanged subtrees

Changes:
  M  bin/clang-19          +2.40 MiB  (new chunks: 18.50 MiB / 98.42 MiB, 81.2% reused)
  X  bin/llvm-config       mode: - -> x  (content unchanged)
  L  bin/clang             symlink: clang-18 -> clang-19
  A  include/clang/New.h   +14.20 KiB
  D  include/clang/Old.h   -9.80 KiB

Summary:
  Files:   1 added, 1 removed, 1 modified (content), 1 modified (executable only), 1 symlink changed
  Logical: +2.40 MiB net (98.43 MiB added/modified on right, 96.03 MiB removed/replaced on left)
  Chunks:  18.51 MiB new, 3.39 GiB reused from left (profile 1; catalog index, zero blob reads)
```

Passing `--chunks` expands modified binaries with their ordered FastCDC chunk
table (byte offset, length, chunk digest, and whether each chunk was reused
from the same file, reused from another file in `left`, or newly introduced) —
giving developers and the future browser explorer exact binary delta insight
without reading a single byte from `chunks/`.

### Walkthrough 4: Idempotent worktree verification in `wt-prep` (stored vs. live)

When `wt-prep` runs on an existing Git worktree where `.tools/llvm` is already
present (`non_empty_existing`), it runs:

```console
$ loom diff lock:llvm path:.tools/llvm --stat --json
```

```json
{
  "schema_version": 1,
  "ok": true,
  "command": "diff",
  "data": {
    "store": {
      "root": "/Users/dev/.loom/store/v1",
      "state": "ready",
      "state_detail": null,
      "schema_version": 2,
      "open_mode": "live_wal",
      "cache_budget_bytes": 21474836480
    },
    "left": {
      "kind": "stored",
      "input": "lock:llvm",
      "tree_digest": {
        "status": "observed",
        "value": "blake3:4b10f8c3a901e4d27c6b8f0123456789abcdef0123456789abcdef0123459a72",
        "source": "catalog_index"
      },
      "snapshot_id": "snap_01JFK7Q8R2A9M4T6V8W0X2Y4Z6",
      "executable_bits": { "status": "observed", "value": true, "source": "catalog_index" }
    },
    "right": {
      "kind": "live_directory",
      "input": "path:.tools/llvm",
      "path": "/work/compiler-next-wt/.tools/llvm",
      "tree_digest": {
        "status": "observed",
        "value": "blake3:4b10f8c3a901e4d27c6b8f0123456789abcdef0123456789abcdef0123459a72",
        "source": "disk_walk"
      },
      "snapshot_id": null,
      "executable_bits": { "status": "observed", "value": true, "source": "disk_walk" },
      "host_metadata": {
        "status": "not_tested",
        "reason": "logical tree diff compares RFC 0001 canonical identity only"
      }
    },
    "identical": true,
    "content_identical": true,
    "folded_subtrees": 0,
    "summary": {
      "added": 0,
      "removed": 0,
      "modified_content": 0,
      "modified_executable": 0,
      "modified_symlink": 0,
      "type_changed": 0,
      "executable_unobservable": 0,
      "non_canonical": 0,
      "added_logical_bytes": 0,
      "removed_logical_bytes": 0,
      "modified_left_logical_bytes": 0,
      "modified_right_logical_bytes": 0,
      "net_logical_bytes_delta": 0,
      "chunks": {
        "status": "skipped",
        "reason": "pass --chunks to compute in-memory FastCDC chunk reuse for modified live files"
      }
    },
    "changes": []
  },
  "warnings": [],
  "error": null
}
```

`wt-prep` sees `ok: true` and `data.identical: true` (or on Windows, where
NTFS/ReFS does not store POSIX executable bits, `right.executable_bits.status
== "not_tested"` and `data.content_identical: true` with zero content/path
changes) and cleanly skips re-hydration as an idempotent no-op. If the
worktree has local edits, `data.identical` is `false` and `data.changes` lists
the exact modified or untracked paths so `wt-prep` can refuse to clobber with a
clear explanation.

### Walkthrough 5: Offline manifest validation and editor schema

```console
$ loom config check
Manifest:  /work/compiler-next/loom.toml (schema = 1, 2 artifacts: ok)
Lockfile:  /work/compiler-next/loom.lock (schema = 1: 1 synced, 1 drifted)
  llvm          ok (recipe_digest matches loom.lock)
  wasm-sysroot  drifted (loom.toml changed since loom.lock; run `loom lock`)
```

```console
$ loom config schema > .vscode/loom.schema.json
```

Editors (Taplo / Even Better TOML / VS Code) get autocomplete and inline
diagnostics for `loom.toml` directly from the installed `loom` binary, and CI
or agents can run `loom config check --json` before attempting any network
access.

## Reference-Level Explanation

### 1. Shared Read-Only Reference Resolution (`resolve_ref_readonly`)

All tree-reading commands (`inspect`, `ls`, `diff`) resolve stored
`<ref>[:<subpath>]` operands through a single pure read-only resolver in
`src/inspect.rs` (replacing ad-hoc calls to `src/ops.rs`'s mutating checkout
resolver):

1. Parse `<ref>[:<subpath>]` using RFC 0001's `parse_ref` (`src/wire.rs`).
2. Open the store strictly through `open_store_readonly(paths)` (`src/catalog.rs`):
   never create directories or `lock`, never open SQLite writable, never run
   startup sync recovery, never write `lockfile_roots` or `usage`, and never
   initiate network I/O.
3. Discover the enclosing workspace (when needed for `lock:<name>` or bare
   `<name>`) using `discover_workspace(manifest_override, &cwd)` (`src/recipe.rs`,
   walking upward and stopping after inspecting any directory containing `.git`).
4. Resolve `RefTarget` deterministically:
   - `RefTarget::Pin(name)`: look up `cat.get_active_pin_by_name(name)` ->
     `cat.get_snapshot(&pin.snapshot_id)`.
   - `RefTarget::Lock(name)`: load workspace `loom.toml` (if present) and
     `loom.lock`; locate `name`. Parse `locked.output.tree_digest` ->
     `TreeDigest`. Look up a matching cached snapshot in `catalog.sqlite` via
     registered `lockfile_roots` first, then `cat.find_snapshot_for_tree(td)`,
     then bare `cat.get_tree(td)` (if an unattached `Tree` object exists). If
     none is cached locally (or the store is `Absent`), return
     `ResolvedRef::UncachedLockArtifact { ... }` so `loom inspect` can render
     partial metadata while `loom ls`, `loom diff`, and subpath-qualified
     `loom inspect` fail cleanly.
   - `RefTarget::Snapshot(sid)`: look up `cat.get_snapshot(sid)`.
   - `RefTarget::DigestPrefix(hex)`: look up `cat.find_trees_by_hex_prefix(hex)`.
     `0` matches -> `LoomError::NotFound`; `> 1` matches ->
     `LoomError::InvalidRef` (ambiguous hex prefix); `1` match -> resolve
     optional `cat.find_snapshot_for_tree(td)` for metadata without requiring a
     snapshot row.
   - `RefTarget::Unprefixed(name)`:
     - If `--manifest <path>` was passed, resolve strictly as `lock:<name>` in
       that manifest's workspace (matching `loom checkout --manifest`).
     - Otherwise check **both** local active pin `cat.get_active_pin_by_name(name)`
       and the enclosing workspace's `loom.toml` / `loom.lock`:
       - If both match with **different** `TreeDigest`s, fail closed with
         `LoomError::AmbiguousRef { name }` (exit `2`, matching RFC 0004 §7).
       - If both match with the **same** `TreeDigest`, merge both provenances
         (pin + workspace lockfile) cleanly without mutating `lockfile_roots`.
       - If neither matches by name and `name.len() >= 8` and all ASCII hex
         digits, fall back to `cat.find_trees_by_hex_prefix(&name.to_ascii_lowercase())`.
5. Resolve `parsed.subpath` via a read-only `resolve_subpath(cat, root_digest,
   &parsed.subpath)` that decodes only the `Tree` objects along the path
   segments. Missing segment -> `LoomError::NotFound` (exit `1`); non-directory
   intermediate segment -> `LoomError::Projection` (exit `2`).
6. **Visibility parity (RFC 0005):** When resolving a reference inside a
   workspace, read-only commands never enumerate unrelated `lockfile_roots`
   paths from other repositories on the machine.

### 2. `loom inspect <ref>[:<subpath>] [--manifest <path>] [--json]`

#### CLI signature

```text
loom inspect [--manifest <PATH>] [--json] <REF>
```

#### Behavior and data model

`inspect_artifact(paths, raw_ref, opts, warnings) -> Result<InspectionOutcome<ArtifactInspectReport>>`:

- **Root target (`subpath.is_empty()`):**
  - `target_kind`: `"directory"` (root `Tree`).
  - `identity`: `input`, `resolved_via` (`"pin" | "lock" | "pin_and_lock" | "snapshot" | "tree_digest"`),
    `tree_digest`, `snapshot_id: Option<String>`, `origin: Option<String>`,
    `created_at: Option<i64>`, `source_summary: Option<String>`.
  - `cached`: `Observation<bool>` (`source: CatalogIndex`).
  - `pins`: list of active Tier 1 pins attached to `snapshot_id` (`pin_id`,
    `name`, `pinned_at`, `reason`). Reserved sync pins are excluded unless
    specifically queried by `snap_<ULID>`.
  - `usage`: `UsageFreshness` (`Recorded { last_used_at }` or `NeverRecorded`,
    advisory only).
  - `workspace`: `Option<InspectWorkspaceProvenance>` (populated when resolved
    via `lock:<name>` or workspace match: `root_dir`, `manifest_path`,
    `lockfile_path`, `artifact_name`, `drift_state: ArtifactDriftState`,
    `recipe_digest`, `platforms`, `source: LockedSource`,
    `pipeline: LockedPipeline`).
  - `portability`: `Observation<PortabilityFacts>`:
    - When cached, computed across all visited directories via
      `check_directory_portability` (`src/wire.rs`) plus `has_symlinks`
      (`source: CatalogIndex`). If `loom.lock` is also present, its recorded
      `portability` is cross-checked; a discrepancy emits
      `LoomWarning::PortabilityFactsMismatch` (`loom::warning::portability_facts_mismatch`).
    - When uncached (`lock:<name>`), reported directly from `loom.lock`
      (`source: Lockfile`).
  - `counts`: `Observation<TreeCounts>` (`directories`, `files`,
    `executable_files`, `empty_files`, `symlinks`).
  - `logical_bytes`: `Observation<u64>`.
  - `distinct_chunk_bytes`: `Observation<u64>` (deduplicated sum of
    `map_chunks.length` across all files in the tree via `snapshot_maps` or
    `chunk_map_index`, `source: CatalogIndex`).
  - `chunk_profiles`: `Vec<u32>` (sorted distinct `profile_id` values observed).
- **Subpath target (`!subpath.is_empty()`):**
  - Requires the `Tree` object to be cached locally.
  - Preserves enclosing `identity` / `workspace` metadata, adds `subpath:
    "a/b/c"`, and sets `target_kind`:
    - `"directory"`: `subtree_digest`, plus `counts`, `logical_bytes`,
      `distinct_chunk_bytes`, and `portability` scoped strictly to that subtree
      (never decoding sibling subtrees).
    - `"file"`: `file: { name, executable, size, file_digest, map_digest,
      profile_id, chunk_count, distinct_chunk_bytes }` (empty files report
      `map_digest: null`, `chunk_count: 0`, `distinct_chunk_bytes: 0`).
    - `"symlink"`: `symlink: { name, target, resolved_in_tree }` using
      `resolve_symlink_in_tree` (`src/wire.rs`). Unlike `loom checkout`,
      inspecting a bare symlink succeeds (`exit 0`).
- **Uncached `lock:<name>` without subpath:**
  - Succeeds (`exit 0`, `ok: true`) even when `store.state == "absent"`.
  - Sets `cached = Observation::observed(false, CatalogIndex)` and marks
    `counts`, `logical_bytes`, and `distinct_chunk_bytes` as
    `Observation::skipped("artifact tree is not cached in local store; run `loom fetch` to populate")`.

### 3. `loom ls <ref>[:<subpath>] [--recursive] [--max-depth <N>] [--long] [--manifest <path>] [--json]`

#### CLI signature

```text
loom ls [-R | --recursive] [--max-depth <N>] [-l | --long] [--manifest <PATH>] [--json] <REF>
```

#### Behavior and invariants

`inspect_ls(paths, raw_ref, opts, warnings) -> Result<InspectionOutcome<LsReport>>`:

- **Bounded subtree walk:** Decodes only `Tree` objects along `subpath` and
  within the requested recursion depth. Default depth is `1` (direct children
  of the target directory). `--recursive` (`-R`) walks unbounded depth (up to
  RFC 0001's `MAX_TREE_DEPTH = 512`). `--max-depth <N>` (`N >= 1`) bounds
  recursion to `N` levels below the target directory (implies recursive listing
  when `N > 1`; `N == 0` is rejected by CLI argument validation).
- **Single-entry subpath:** If `<ref>:<subpath>` resolves to a `File` or
  `Symlink`, `entries` contains that single entry (`path` set to the requested
  subpath, `name` set to its final segment) and `target_kind` is `"file"` or
  `"symlink"`.
- **Canonical ordering:** Every directory's entries are emitted strictly in raw
  UTF-8 byte order (native RFC 0001 `Tree` order). Under `--recursive`,
  traversal is deterministic pre-order depth-first (a directory entry appears
  immediately before its descendants).
- **Zero blob reads:** Never touches `chunks/`.
- **JSON `LsEntry` schema:**
  - `path`: canonical POSIX relative path (`"bin/clang"`).
  - `name`: final segment (`"clang"`).
  - `kind`: `"dir" | "file" | "symlink"`.
  - `tree_digest`: `Option<String>` (present for `"dir"`).
  - `executable`: `Option<bool>` (present for `"file"`).
  - `size`: `Option<u64>` (present for `"file"`).
  - `file_digest`: `Option<String>` (present for `"file"`).
  - `target`: `Option<String>` (present for `"symlink"`).
- `--long` (`-l`) affects human terminal rendering only; `--json` always emits
  full `LsEntry` fields.

### 4. `loom diff <left> <right> [--chunks] [--stat] [--manifest <path>] [--json]`

#### CLI signature

```text
loom diff [--chunks] [--stat] [--manifest <PATH>] [--json] <LEFT> <RIGHT>
```

#### Operand grammar (`DiffTarget`)

Each positional operand `<LEFT>` and `<RIGHT>` is parsed purely syntactically as
a `DiffTarget` before calling `parse_ref` — **never** by probing `Path::exists()`:

1. **Explicit `path:` prefix:** If the operand starts with `path:`, strip the
   `path:` prefix and treat the entire remainder verbatim as a local filesystem
   path (`DiffTarget::LivePath(PathBuf)`).
   - No `:` subpath splitting is performed on the remainder, so bare
     single-segment directory names (`path:build`), Windows drive paths
     (`path:C:\work\.tools\llvm`), relative paths (`path:.tools/llvm`),
     absolute paths (`path:/tmp/out`), and POSIX paths containing `:`
     (`path:dir:v1`) parse unambiguously. Scripts and automation (`wt-prep`)
     should prefer `path:<dir>`.
   - Empty path (`path:`) fails with `LoomError::InvalidRef` (exit `1`).
   - RFC 0001's `validate_identifier` is **not** changed; if a user has an
     existing Tier 1 pin literally named `path`, `pin:path` or `pin:path:sub`
     continues to resolve cleanly.
2. **Unambiguous syntactic local paths:** Because RFC 0001's
   `validate_identifier` forbids `/`, `\`, and leading `.`, any operand matching
   one of the following syntactic forms can never collide with a valid Loom
   reference and resolves directly to `DiffTarget::LivePath(PathBuf)` (enabling
   native bash/zsh/PowerShell tab-completion for interactive CLI use):
   - Exact `.` or `..`, or starting with `./`, `../`, `/`, `.\`, `..\`, or `\`.
   - Windows drive-letter path: ASCII letter followed by `:\` or `:/` (for
     example `C:\work\.tools\llvm` or `D:/out`).
   - Any operand containing `/` or `\` *before* any `:` (for example
     `.tools/llvm`, `build/out`, or `dir/file:v1`).
3. **Stored reference:** Otherwise, parse the operand via RFC 0001 `parse_ref`
   as `DiffTarget::Stored(ParsedRef)`.

This supports all four combinations symmetrically: stored vs. stored, stored
vs. live, live vs. stored, and live vs. live (which does not require opening
`~/.loom/store` at all).

#### Stored-vs-stored Merkle-folded comparison

Given `(left_entry, right_entry)`:

- **Directory vs. directory (`left_td`, `right_td`):**
  1. **Merkle fold:** If `left_td == right_td`, return immediately without
     calling `cat.get_tree(...)` and increment `folded_subtrees`.
  2. Decode both `Tree` objects (`cat.get_tree`, verifying BLAKE3 integrity on
     every decoded object) and run a linear two-pointer merge over their
     strictly UTF-8-sorted `entries`.
  3. Classify each key:
     - Only in `right` -> `added` (if directory, walk right subtree to collect
       added entries/bytes unless `--stat` omits per-entry listings from human
       output; `--json` always reports exact counts and bytes).
     - Only in `left` -> `removed`.
     - Both `Directory` -> recurse (folding immediately if child `tree_digest`s
       match).
     - Both `File`:
       - Same `file_digest` and same `executable` -> unchanged.
       - Same `file_digest` and different `executable` -> `modified_executable`.
       - Different `file_digest` -> `modified_content` (with
         `executable_changed: left.executable != right.executable`).
     - Both `Symlink`:
       - Same `target` -> unchanged.
       - Different `target` -> `modified_symlink`.
     - Different `TreeEntryKind` -> `type_changed` (`left_kind`, `right_kind`,
       plus logical byte counts of any replaced file or subtree).
- **Single-entry subpath comparison:** If both operands resolve to single files
  (e.g. `loom diff pin:sdk-1:bin/clang pin:sdk-2:bin/clang`), compare those two
  entries directly; if one resolves to a directory and the other to a file or
  symlink, report a root `type_changed`.

#### Stored-vs-stored FastCDC chunk delta (zero `chunks/` reads)

- **Summary chunk delta (`summary.chunks: Observation<ChunkDiffSummary>`):**
  - When comparing stored trees, `summary.chunks` is `Observed` (`source:
    CatalogIndex`) with zero reads from `chunks/`:
    - For full-snapshot endpoints (`subpath.is_empty()` and `snapshot_id`
      known), query distinct `(chunk_digest, length)` sets $C_{\text{left}}$
      and $C_{\text{right}}$ directly from `snapshot_maps JOIN map_chunks` in
      SQLite (preserving Merkle folding on `Tree` decoding while still
      capturing cross-file chunk reuse from unchanged subtrees!).
    - For subtree or bare-`TreeDigest` endpoints, gather distinct chunk sets
      over the compared subtree via `tree_edges` / `Tree` file entries joined
      to `snapshot_maps` (or `chunk_map_index` fallback).
    - Compute exact set differences:
      - `new_chunk_bytes` = $\sum_{c \in C_{\text{right}} \setminus C_{\text{left}}} \text{len}(c)$
      - `reused_chunk_bytes` = $\sum_{c \in C_{\text{right}} \cap C_{\text{left}}} \text{len}(c)$
      - `removed_chunk_bytes` = $\sum_{c \in C_{\text{left}} \setminus C_{\text{right}}} \text{len}(c)$
      - `new_chunks`, `reused_chunks`, `removed_chunks` counts
      - `left_profile_ids`, `right_profile_ids`
    - If `left_profile_ids != right_profile_ids`, emit
      `LoomWarning::MixedChunkProfiles` (`loom::warning::mixed_chunk_profiles`)
      explaining that chunk reuse is reduced across distinct chunking profiles.
    - If any non-empty file in a stored tree lacks a `ChunkMap` in `objects`,
      fail closed with `LoomError::CatalogIntegrity` (exit `2`).
- **Per-file chunk breakdown (`--chunks`):**
  - For each `modified_content` file (and `added` non-empty file), decode the
    file's `ChunkMap` (`cat.get_chunk_map`) and emit ordered `FileChunkDelta`
    entries: `{ offset, length, chunk_digest, reuse: "reused_same_file" |
    "reused_other_file" | "new" }`, plus per-file `new_chunk_bytes` and
    `reused_chunk_bytes`.

#### Live local directory semantics (`path:<dir>`)

Promote `compute_tree_digest_readonly` from `src/sync.rs` into a shared,
purely read-only live-tree walker (`build_live_tree_readonly`) with four
explicit guarantees:

1. **Zero side effects (`ax:inspection-preserves-state`):** Never creates or
   writes `~/.loom/store`, never modifies `<dir>`, never follows symlinks
   (`fs::symlink_metadata`, `O_NOFOLLOW`), and never uses `unsafe mmap`.
2. **Canonical identity, containment, and non-canonical reporting:**
   - Root must exist and be a real directory (not a file or symlink); missing
     path -> `LoomError::NotFound` (exit `1`); non-directory ->
     `LoomError::Projection` (exit `2`).
   - Walks canonical directories, regular files, and symlinks up to
     `MAX_TREE_DEPTH = 512`.
   - Non-canonical entries encountered inside `<dir>` — special files (FIFOs,
     sockets, device nodes), non-UTF-8 or invalid RFC 0001 entry names,
     symlinks with absolute/escaping/cyclic targets (checked via
     `validate_tree_symlinks` from `src/wire.rs`), or subtrees exceeding
     `MAX_TREE_DEPTH` — are **reported as structured `non_canonical` diff
     items** (`kind: "non_canonical"`, `non_canonical_reason`, `detail`,
     counted in `summary.non_canonical`) rather than aborting on the first
     violation. Scanning continues over the remaining canonical entries so
     humans and `wt-prep` see the full set of dirty and non-canonical paths in
     one pass.
   - When a live directory contains zero `non_canonical` entries, its
     `tree_digest` is `Observation::observed("blake3:...", DiskWalk)`. When one
     or more `non_canonical` entries are present, that live endpoint has no
     canonical RFC 0001 `TreeDigest`: its `tree_digest` is
     `Observation::not_tested("live directory contains non-canonical entries")`
     and both `data.identical` and `data.content_identical` are `false`.
     (`loom ingest` and `loom sync` continue to fail closed on non-canonical
     entries.)
   - Streams every regular file through BLAKE3 in parallel using `rayon`
     (never skipping files based on `mtime` or `size`, which are outside
     logical identity).
3. **Per-file quiescence check:**
   - Opens each regular file with `O_NOFOLLOW` and captures `FileIdentity`
     (`dev`, `ino`, `size`, `mtime`, `ctime` from `src/fs_meta.rs`) on the open
     handle before and after streaming its bytes (reusing `src/sync.rs`'s
     Stage 1/2 check with zero extra traversal).
   - If a file changes mid-read or disappears mid-walk, fail closed with exit
     `1` (`LoomError::DiffQuiescenceViolation`, `loom::diff::quiescence_violation`,
     transient retryable race) so callers like `wt-prep` can never receive a
     bogus `identical: true` from a racing directory.
4. **Honest host-metadata and Windows executable-bit reporting (`ax:shared-legible-truth`):**
   - Non-canonical host metadata (ACLs, xattrs, Windows ADS, restrictive Unix
     modes, timestamps) is **not** rejected during `loom diff` (unlike `loom
     sync`, which replaces the directory). Instead, the live endpoint records
     `host_metadata: Observation::not_tested("logical tree diff compares RFC
     0001 canonical identity only")`.
   - On Unix (`cfg(unix)`), the live endpoint records
     `executable_bits: Observation::observed(true, DiskWalk)`.
   - On non-Unix / Windows (`!cfg(unix)`), where `unix_executable_flag` in
     `src/ops.rs` cannot observe POSIX `0o100` mode bits, the live endpoint
     records `executable_bits: Observation::not_tested("host filesystem does
     not store POSIX executable mode bits")`:
     - Files with identical `file_digest` whose stored side has `executable =
       true` and live Windows side reports `false` are classified as
       `executable_unobservable` rather than `modified_executable`.
     - `data.identical` remains strict canonical `TreeDigest` equality
       (`left_tree_digest == right_tree_digest`), while `data.content_identical`
       is `true` iff there are zero `added`, `removed`, `modified_content`,
       `modified_symlink`, `type_changed`, or observable `modified_executable`
       changes.
   - **Live `--chunks`:** Without `--chunks`, `summary.chunks` is
     `Observation::skipped("pass --chunks to compute in-memory FastCDC chunk
     reuse for modified live files")`. With `--chunks`, Loom runs in-memory
     `fastcdc::v2020::StreamCDC` (`PROFILE_FASTCDC_V2020_BASELINE = 1`, zero
     writes to `BlobStore`) on only the `added` and `modified_content` live
     files and reports exact `new_chunk_bytes` and `reused_chunk_bytes` against
     the other side's chunk set.

#### Exit-code discipline for `loom diff`

To preserve RFC 0005's four-value exit-code table (`0` ok, `1` general/I/O
error, `2` policy/integrity/compatibility refusal, `3` ambiguous recovery),
`loom diff` exits **`0`** whenever comparison completes cleanly — whether
`data.identical` is `true` or `false`. Scripts and wrappers (`wt-prep`, CI,
agents) read `data.identical` (and `data.content_identical` on Windows) from
`--json` without conflating "trees differ" with "command failed".

### 5. `loom config check` and `loom config schema`

#### CLI signatures

```text
loom config check [--manifest <PATH>] [--frozen] [--json]
loom config schema [--target manifest|lock] [--json]
```

#### `loom config check`

Purely offline workspace validation — **never** opens `~/.loom/store` and
**never** touches the network:

1. Resolves `loom.toml` via `--manifest <PATH>` or `discover_workspace`
   (stopping at `.git`). Missing manifest -> `LoomError::RecipeInvalid`
   (`exit 1`).
2. Validates `loom.toml` against the exact rules of `LoomManifest::load`
   (`src/recipe.rs`): TOML 1.0 syntax, `schema = 1`, `deny_unknown_fields`,
   non-empty `[artifacts]`, RFC 0001 identifier rules, deduplicated valid
   `platforms`, `https://`-only URLs, valid 64-hex `sha256`, safe
   project-relative `source.path`, and strict transform phase order
   (`gunzip|unzstd? -> raw|untar|unzip -> strip_prefix* -> subpath*`, no
   decompressor before `unzip`, no tree ops after `raw`).
3. Collects structured per-artifact diagnostics (`artifact`, `field`, `code`,
   `message`, `help`) so an author or editor sees all manifest errors in one
   pass rather than fixing one at a time.
4. For every `source = { path = "..." }` entry, checks locally (no-follow
   containment inside `project_dir`) whether the referenced regular file exists
   and records `local_source_present: Observation<bool>` (`source: DiskWalk`),
   emitting a warning (`loom::warning::missing_local_source`) if absent rather
   than assuming network/build artifacts are already generated.
5. If a sibling `loom.lock` exists, parses and validates it (`schema = 1`,
   `deny_unknown_fields`, valid canonical digests, unique sorted artifact
   names) and computes offline `recipe_digest` parity per artifact (`synced`,
   `lockfile_drifted`, `unlocked`, `stale_in_lockfile`).
   - Without `--frozen`: valid `loom.toml` (and valid `loom.lock`, if present)
     exits **`0`** even if `loom.lock` has drift (drift is surfaced clearly in
     human output and `data.lockfile.drift_summary`). Invalid `loom.toml` or
     corrupt `loom.lock` exits **`1`** (`loom::recipe::invalid`).
   - With `--frozen`: missing or drifted `loom.lock` fails with
     `LoomError::LockfileDrift` (`exit 2`, matching `loom fetch --frozen` and
     `loom checkout --frozen`).

#### `loom config schema`

- Default target is `manifest` (`loom.toml`, `schema = 1`); optional `--target
  lock` emits the schema for `loom.lock` (`schema = 1`).
- Emits a self-contained **JSON Schema Draft 2020-12** document with `$schema`,
  `$id`, `title`, `additionalProperties: false`, identifier/URL/SHA-256 regex
  `pattern`s, `platforms` enum + `uniqueItems: true`, `oneOf` source unions,
  and tagged `op` transform unions.
- **Honest expressiveness boundary:** Static JSON Schema catches structural
  typos, unknown fields, bad URLs/hashes, and invalid transform arguments in
  editors; cross-step ordering constraints (such as forbidding `strip_prefix`
  after `subpath` or `gunzip` before `unzip`) are encoded as tightly as Draft
  2020-12 allows and enforced definitively by `loom config check` and
  `LoomManifest::load`. A unit test validates the emitted schema against
  positive and negative `loom.toml` fixtures so the emitted schema never drifts
  from `src/recipe.rs`.
- **Interaction with global `--json`:**
  - `loom config schema` (without `--json`) writes the raw JSON Schema document
    directly to `stdout` so `loom config schema > loom.schema.json` works with
    Taplo / VS Code out of the box.
  - `loom --json config schema` wraps the schema inside the standard RFC 0005
    `JsonEnvelope` (`command: "config schema"`, `data: { target,
    manifest_schema_version: 1, json_schema: { ... } }`).

### 6. `StoreOpenState`, `--json` Envelope, Warnings, and Exit Codes

All new commands share RFC 0005's `JsonEnvelope<T>` (`schema_version = 1`),
`WarningCollector`, and four-value exit-code table:

| Command | `Absent` | `Incomplete*` | `Incompatible` (`NewerSchemaVersion` / `ReadOnlyWal`) | `Ready` |
| --- | --- | --- | --- | --- |
| `loom inspect lock:<name>` (no subpath) | `exit 0` (partial lockfile report) | `exit 1` (`loom::store::incomplete`) | `exit 2` | `exit 0` |
| `loom inspect <other>` / with subpath | `exit 1` (`loom::store::not_found`) | `exit 1` | `exit 2` | `exit 0` |
| `loom ls <ref>` | `exit 1` (`loom::store::not_found`) | `exit 1` | `exit 2` | `exit 0` |
| `loom diff <ref> <ref>` or `<ref> path:<dir>` | `exit 1` (`loom::store::not_found`) | `exit 1` | `exit 2` | `exit 0` |
| `loom diff path:<dirA> path:<dirB>` | `exit 0` (store not opened) | `exit 0` (store not opened) | `exit 0` (store not opened) | `exit 0` |
| `loom config check` / `config schema` | `exit 0` (store not opened) | `exit 0` (store not opened) | `exit 0` (store not opened) | `exit 0` |

#### New diagnostic & warning codes (additive)

- **Errors (`src/error.rs`):**
  - `loom::store::not_cached` (exit `1`, `ErrorCategory::General`): a
    `lock:<name>` artifact is valid in `loom.lock` but its `Tree` is not in
    `catalog.sqlite` when `ls`, `diff`, or subpath `inspect` requires it
    (with `help: "Run \`loom fetch --artifact <name>\` to populate the local store."`).
- **Warnings (`src/diag.rs`):**
  - `loom::warning::mixed_chunk_profiles`: `loom diff` compared two trees whose
    files were chunked with different `profile_id`s.
  - `loom::warning::portability_facts_mismatch`: `loom inspect` detected that
    a cached tree's computed `PortabilityFacts` differed from `loom.lock`.
  - `loom::warning::missing_local_source`: `loom config check` found a
    `source = { path = "..." }` file not currently present on disk.

#### Bounded query discipline (extending RFC 0005 / 0006)

- `loom inspect` (root or subpath), `loom ls`, and stored-vs-stored `loom diff`
  are strictly **Tier A** bounded SQLite queries: they decode only the
  referenced `Tree` and `ChunkMap` rows in `catalog.sqlite` and never walk
  `chunks/` on disk or read unrelated workspaces.
- `loom diff` with a `path:<dir>` operand reads only `<dir>` (streaming BLAKE3
  without `unsafe mmap`, plus in-memory FastCDC on modified files only when
  `--chunks` is passed) and never writes to `~/.loom/store`.
- `loom config check` and `loom config schema` read only the workspace's
  `loom.toml` / `loom.lock` (plus `symlink_metadata` on declared local source
  paths) and never open `~/.loom/store`.

## Drawbacks

- **Larger CLI surface:** Adds four top-level verbs (`inspect`, `ls`, `diff`,
  `config`) to the twelve existing commands in `src/main.rs`. Mitigated by
  grouping them cleanly under an *Inspect & Compare* section in root `--help`
  and keeping every command strictly read-only.
- **Live-directory diff reads every regular file:** Because Loom deliberately
  excludes `mtime` and inode numbers from logical identity
  (`ax:logical-identity-over-physical-layout`), `loom diff lock:llvm
  path:.tools/llvm` must stream BLAKE3 over every regular file in `.tools/llvm`
  rather than trusting `mtime` like `git status`. With `rayon` + BLAKE3 SIMD
  this hashes multi-gigabyte trees in a fraction of a second on NVMe SSDs, but
  on spinning disks or network mounts it will be noticeably slower than a
  stat-only check.
- **Bare single-segment local directories still need `./` or `path:`:**
  Interactive users get stock bash/zsh/PowerShell tab-completion for
  `./build`, `../other`, `/abs/dir`, `.tools/llvm`, and `C:\work\llvm`, while a
  bare single-segment name like `build` remains a stored reference unless
  written `./build` or `path:build`. That keeps parsing 100% syntactic with
  zero `Path::exists()` guessing.
- **Cross-platform executable-bit asymmetry on live diffs:** Distinguishing
  `identical` from `content_identical` adds one extra boolean and change kind
  (`executable_unobservable`) to `DiffReport`, which consumers must understand.
  Hiding that distinction would either break Windows worktree hydrators or lie
  about `TreeDigest` equality.
- **Schema maintenance discipline:** `loom config schema` must stay locked to
  `src/recipe.rs` whenever `loom.toml` evolves; mitigated by fixture-backed
  conformance tests in CI.

## Rationale and Alternatives

### 1. First-class stored-vs-live `loom diff` vs. keeping Stage 0's deferral

The Stage 0 idea note deferred stored-vs-live comparison to a follow-up RFC.
Dogfooding `tools/wt-prep` disproved the assumption that stored-vs-stored diff
was sufficient on its own: `wt-prep` needed idempotent verification of an
existing `.tools/llvm` directory immediately, and `src/sync.rs` already
implemented `compute_tree_digest_readonly`. Deferring stored-vs-live comparison
would force `wt-prep` (and every future worktree/CI wrapper) either to
reimplement Loom's RFC 0001 `Tree` canonicalizer outside Loom or to delete and
re-checkout gigabytes on every run. Including `path:<dir>` here reuses the same
`DiffReport` schema and `Observation<T>` honesty model once instead of building
two parallel comparison engines.

### 2. Live-directory operand grammar: `path:<dir>` + syntactic paths vs. alternatives

- **Alternative A — Dedicated flag (`loom diff <ref> --working-tree <dir>`):**
  Preserves shell tab-completion even for bare single-segment names, but is
  asymmetric (harder to flip `left`/`right` direction or compare two local
  directories) and splits the CLI signature between two positional arguments
  and one positional + one flag.
- **Alternative B — Strict `path:<dir>` only (no syntactic sugar):**
  Gives one rule everywhere, at the cost of breaking shell tab-completion on
  every interactive `./...` or `/...` invocation. Because RFC 0001
  `validate_identifier` already forbids `/`, `\`, and leading `.`, accepting
  unambiguous syntactic path forms alongside canonical `path:<dir>` recovers
  tab-completion with zero `Path::exists()` heuristics and zero collision with
  valid Loom references.
- **Alternative C — `Path::exists()` fallback:** Rejected as a classic footgun:
  a typoed ref silently changes meaning if a matching directory happens to
  exist in CWD, and a missing directory gets misreported as "artifact not
  found".
- **Alternative D — Standalone `loom tree-hash <dir>` only:** A bare hash
  command would let `wt-prep` detect *whether* `.tools/llvm` matches
  `locked_tree_digest` on Unix, but fails on Windows (where `executable = false`
  makes the raw hash mismatch every Unix-executable artifact) and gives zero
  explanation of *which* files were edited when the hash differs.

### 3. Exit code `0` on differences vs. POSIX `diff` exit `1`

POSIX `diff` and `git diff --exit-code` return `1` when inputs differ and `2`
on errors. Loom's RFC 0005 contract already assigns exit `1` to general/I/O
errors (`LoomError::Io`, `LoomError::NotFound`, `LoomError::StoreIncomplete`)
and exit `2` to policy/integrity/compatibility refusals. Returning `1` for a
normal non-empty diff would break every `--json` consumer that checks exit
codes consistently across `loom` subcommands. Returning `0` on a clean diff and
reporting `data.identical: bool` preserves RFC 0005 uniformity.

### 4. Structural + chunk diff by default vs. unified text `--patch`

Loom stores binary SDKs, compiled toolchains, archives, and media corpora
alongside text headers. Reading chunk blobs from `chunks/` by default to
compute line-by-line patches would violate Tier A catalog-only speed and blow
up on `100 MiB` binaries. Structural + FastCDC chunk-reuse diff works uniformly
for every file type with zero blob I/O; opt-in text `--patch` remains a clean
future extension.

### 5. Emitting JSON Schema from `loom config schema` vs. hand-maintained docs

Hand-maintained editor schemas inevitably drift from `src/recipe.rs`. Shipping
`loom config schema` directly in the binary (with CI tests against `LoomManifest::load`)
ensures editors, CI pipelines, and coding agents always validate against the
exact installed `loom` version.

### 6. Doing nothing

Without RFC 0007, inspecting a single header inside a `4 GiB` locked SDK still
requires `loom checkout`, binary upgrades remain opaque, `wt-prep` cannot
idempotently verify existing worktree directories, and `loom.toml` authors have
no offline validation or editor schema.

## Prior Art

- **Git (`git ls-tree`, `git diff-tree`, `git diff --stat`, `git cat-file`):**
  Demonstrates the value of separating fast Merkle-tree listing/diffing from
  working-tree checkout, and serves as a cautionary tale on ref-vs-path
  ambiguity (`git diff foo` requiring `--`).
- **Nix (`nix store ls`, `nix-diff`):** Read-only inspection and structural
  comparison over content-addressed/store paths without copying outputs.
- **OCI / container tooling (`crane ls`, `dive`):** Inspecting image manifests
  and layer/file deltas without extracting tarballs to disk.
- **Taplo / Even Better TOML + `schemars` / JSON Schema Draft 2020-12:**
  Standard convention for CLI tools (`cargo`, `ruff`, `biome`, `wrangler`) to
  emit their own canonical JSON Schema for zero-drift editor validation.

## Unresolved Questions

### Settled Design Decisions (Stage 1 -> 2)

1. **Live-directory operand syntax:** Canonical `path:<dir>` (verbatim
   remainder, recommended for scripts and bare single-segment names) plus
   unambiguous syntactic local paths (`./`, `../`, `/`, `\`, `C:\...`, or `/` /
   `\` before `:`) with zero `Path::exists()` guessing.
2. **Non-canonical live entries during `loom diff`:** Reported as structured
   `non_canonical` diff items so full diffs complete in one pass, setting
   `identical = false`, `content_identical = false`, and live
   `tree_digest = Observation::not_tested(...)` (`ingest`/`sync` remain
   fail-closed).
3. **Zero-blob scope:** Strictly catalog-only (`chunks/` untouched) across all
   four commands in RFC 0007; opt-in UTF-8 `--patch` and `loom cat` remain
   deferred to a follow-up RFC.
4. **Exit-code contract for `loom diff`:** Always exit `0` on a completed
   comparison (no `--exit-code` flag in RFC 0007), preserving RFC 0005's
   `0`/`1`/`2`/`3` error taxonomy cleanly.
5. **Working defaults carried into Stage 2:** Keep `<ref>[:<subpath>]` as the
   sole canonical address (deferring `loom://` URIs until an editor
   `FileSystemProvider` needs one); keep `loom inspect` focused on stored/locked
   references; omit `loom config preview`; hand-build the Draft 2020-12 JSON
   Schema in `src/recipe.rs` with fixture conformance tests (no `schemars`
   dependency); map live-diff `DiffQuiescenceViolation` to exit `1`.

### Details to settle during Stage 2 (Implementation)

- Exact Draft 2020-12 JSON Schema encoding for transform phase ordering in
  `src/recipe.rs` and its positive/negative conformance fixtures.
- Human-readable column alignment, truncation widths, and ANSI styling for
  `loom ls -l` and `loom diff --chunks` on narrow terminals.

### Questions for Stage 3 observation

- Real-world latency of `loom diff lock:<name> path:<dir>` on multi-gigabyte
  SDK worktrees across APFS, ext4/XFS, and Windows NTFS/ReFS (determining
  whether a future opt-in stat-cache hint is ever needed or if parallel BLAKE3
  streaming is already fast enough).
- Whether `wt-prep` and editor extensions need additional fields on
  `ArtifactInspectReport` or `DiffReport` once exercised daily.

## Future Possibilities

- **Opt-in text `--patch` and external difftool integration** reading local
  `chunks/` blobs for UTF-8 files while keeping default `loom diff` zero-blob.
- **Interactive browser tree explorer & binary chunk-diff visualizer**
  consuming `loom inspect --json`, `loom ls --json`, and `loom diff --chunks
  --json` directly (see `ideas/interactive-local-store-explorer.md`).
- **Editor extension / VS Code `FileSystemProvider`** pairing `loom config
  schema`, `loom config check --json`, and `loom ls --json` for read-only
  artifact browsing and live `loom.toml` authoring diagnostics.
- **FUSE / virtual filesystem mounts** remain explicitly out of scope per
  `ax:portability-and-reality-first`.


