---
stage: available
axioms:
  - inspection-preserves-state
  - shared-legible-truth
---

# RFC 0005: Read-Only Artifact and Store Inspection

## Summary

This RFC defines Loom's non-creating read path, structured observation and
warning model, workspace-scoped default visibility, versioned `--json` output
envelope (`schema_version = 1`), and CLI exit-code contract across read
commands (`status`, `verify`, `gc --dry-run`, `recover --dry-run`, `unpin
--dry-run`, and future `inspect`, `ls`, `diff`, and `doctor`) as well as the
matching mutating invocations (`gc`, `recover`, `unpin`) that return the same
typed report structs (`dry_run: false`). Every surface built on Loom, whether a
developer at a terminal, a coding agent, an editor extension, or a browser
explorer, reads from the same typed Rust report structs without creating store
directories, writing lock or WAL files, triggering recovery, or leaking
unrelated local workspaces.

## Motivation

Before a developer or a coding agent runs a mutating command like `loom
checkout --frozen`, `loom fetch`, `loom sync`, or `loom gc`, they need answers
to basic read questions: Does a store exist at this path? Which artifacts from
this workspace's `loom.lock` are cached locally, and which would require a
network fetch? Are any registered lockfiles unreadable or any sync journals
interrupted? What would garbage collection or recovery change?

Consider a concrete situation that happens routinely on a real machine. A
developer and a coding agent are working inside `/work/compiler-next`, which
has a `loom.toml` and `loom.lock` pinning `acme-sdk` and `test-fixtures`. On
the same laptop, the developer also has a private client repository at
`/Volumes/ClientDrive/secret-app/loom.lock` whose external drive is currently
disconnected, plus an interrupted `loom sync` journal left over from an
earlier crash. Meanwhile, the same project's CI job runs on a fresh runner
where `~/.loom/store/v1/` does not exist yet.

Inspecting Loom's current implementation (`src/catalog.rs`, `src/retention.rs`,
`src/ops.rs`, `src/sync.rs`, `src/diag.rs`, `src/main.rs`) shows four concrete
gaps when humans and tools try to answer those questions today:

1. **Ad-hoc store-open states.** `StorePaths::try_acquire_shared_existing` and
   `Catalog::open_readonly_consistent` in `src/catalog.rs` already avoid
   creating files on disk, check `PRAGMA user_version`, and refuse to fall back
   to SQLite `?immutable=1` when a non-empty `catalog.sqlite-wal` sits on a
   read-only mount. However, `open_readonly_consistent` collapses distinct
   conditions (missing `catalog.sqlite` in a partially populated store, schema
   version `0`, newer schema version, and read-only uncheckpointed WAL) into
   opaque `LoomError::Catalog(String)` errors. Each read command repeats
   `if paths.exists_on_disk()` branching by hand, and `recover_command` in
   `src/sync.rs` skips opening the catalog during `--dry-run`, so it cannot
   distinguish an absent store from an initialized store with zero pending
   journals.
2. **Unbounded disk walks on routine status.** `store_status` in
   `src/retention.rs` calls `LooseBlobStore::list_all()` and runs `fs::metadata`
   on every chunk file under `chunks/xx/<hex>`, then loads every snapshot in
   `snapshots` and its `map_chunks` rows to compute global status. On a store
   with hundreds of Tier 3 snapshots and hundreds of thousands of loose chunks,
   answering a local question about `/work/compiler-next` walks the entire
   chunk directory tree on disk.
3. **Human-only output, flat exit codes, and out-of-band warnings.** `src/main.rs`
   has no `--json` flag and returns `miette::Result<()>`, so every failure exits
   with status `1`: a broken disk, a `--frozen` lockfile drift error, an
   `--offline` cache miss, a `loom verify` digest mismatch, and a State 4
   ambiguous sync recovery are indistinguishable to a script or agent without
   scraping prose. Although `src/diag.rs` already keeps library code free of
   direct `stderr` writes via `LoomWarning` and `with_warning_sink`, those
   warnings are neither serializable nor attached to returned reports, and
   `SCOPED_WARNING_SINK` uses a `thread_local!` that would miss warnings emitted
   on `rayon` worker threads.
4. **Global-only reporting leaks unrelated workspaces.** Running `loom status`
   inside `/work/compiler-next` dumps every Tier 1 pin, every registered
   `loom.lock` path on the machine, and every Tier 3 snapshot. For a developer,
   the current project gets buried; for a workspace-scoped agent or editor
   plugin, unrelated filesystem paths and project names from other repositories
   are unnecessarily exposed in its context.

Loom's constitution sets two clear requirements here:
`ax:inspection-preserves-state` ("Looking at a store, artifact, or workspace
never creates a store, fetches content, changes retention, resumes recovery, or
modifies a checkout") and `ax:shared-legible-truth` ("distinguishing observed
facts from estimates or unchecked references across terminal, browser, editor,
and agent interfaces"). This RFC turns both axioms into a concrete Rust API,
observation model, `--json` envelope, and exit-code contract.

## Guide-Level Explanation

### The Shared Mental Model

When a developer and an agent look at a Loom store together, both should reason
from the same four concepts rather than translating between a terminal summary
and a different machine schema:

1. **Named store states.** Every read starts by classifying the store directory
   without modifying it:
   - `absent`: no Loom store files exist at the resolved path yet.
   - `incomplete`: some store files exist (such as `chunks/` or `snapshots/`),
     but `catalog.sqlite` is missing or uninitialized (`user_version = 0`).
   - `incompatible`: the store exists, but this binary cannot safely read it
     (its `catalog.sqlite` schema is newer than this binary supports, or it
     sits on a read-only mount with an uncheckpointed `-wal` file).
   - `ready`: `catalog.sqlite` opened cleanly at a compatible schema version
     and reflects committed state.
2. **Explicit observation status instead of invented zeroes.** When a check
   cannot run or a value comes from catalog metadata rather than a full disk
   walk, the report says so explicitly using five statuses:
   - `observed`: directly read and verified from the authoritative source for
     this query.
   - `estimated`: derived from an index or partial source without a full
     reconciliation pass (for example, catalog `map_chunks.length` totals when
     `chunks/` was not walked on disk).
   - `unreadable`: the target exists or is registered, but reading or parsing
     it failed (for example, `/Volumes/ClientDrive/secret-app/loom.lock` on a
     disconnected drive, or a corrupt `.loom-journal`).
   - `skipped`: deliberately omitted because of scope or mode (for example,
     global Tier 3 snapshots during a workspace-scoped check, or startup
     recovery on a read-only store).
   - `not_tested`: requires an operation this command is not permitted to run
     (for example, filesystem CoW cloning capability during passive inspection).
3. **Workspace-scoped by default, global on request.** When run inside a
   directory containing `loom.toml` or `loom.lock` (or with `--manifest`),
   `loom status` answers questions about *that* workspace first and does not
   enumerate unrelated project paths, pins, or journals. Passing `--all`
   requests the global store view explicitly.
4. **One JSON envelope and four exit codes.** Every supported command emits one
   JSON document on `stdout` under `--json`, whether it succeeds (`ok: true`)
   or fails (`ok: false`), paired with a small exit-code table (`0` ok, `1`
   general/I/O error, `2` policy/integrity/compatibility refusal, `3` ambiguous
   sync recovery).

### Walkthrough: Four Moments in Practice

#### 1. Fresh CI Runner (Absent Store)

On a brand-new CI runner where `~/.loom/store/v1/` has never been created, an
agent or setup script checks what `/work/compiler-next` needs:

```console
$ loom status --json
```

```json
{
  "schema_version": 1,
  "ok": true,
  "command": "status",
  "data": {
    "scope": "workspace",
    "store": {
      "root": "/home/runner/.loom/store/v1",
      "state": "absent",
      "state_detail": null,
      "schema_version": null,
      "open_mode": null,
      "cache_budget_bytes": 21474836480
    },
    "workspace": {
      "manifest_path": "/work/compiler-next/loom.toml",
      "lockfile_path": "/work/compiler-next/loom.lock",
      "lockfile_status": "observed",
      "artifacts": [
        {
          "name": "acme-sdk",
          "locked_tree_digest": "blake3:4b10f8c3a901e4d27c6b8f0123456789abcdef0123456789abcdef0123459a72",
          "cached": { "status": "observed", "value": false }
        },
        {
          "name": "test-fixtures",
          "locked_tree_digest": "blake3:91d4c08a77fe2309b8a1c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f73e12",
          "cached": { "status": "observed", "value": false }
        }
      ]
    },
    "global": null
  },
  "warnings": [],
  "error": null
}
```

Exit code is `0`. No directory, `lock` file, or `catalog.sqlite` was created
under `/home/runner/.loom/store/v1`. Both a human reading the terminal output
and an agent reading `--json` see the exact same fact: the store is `absent`,
and neither locked artifact is cached locally yet.

#### 2. Active Laptop with a Disconnected External Drive

Back on the developer's laptop inside `/work/compiler-next`, `loom status
--json` stays scoped to `/work/compiler-next` and reads only the SQLite rows
for `acme-sdk` and `test-fixtures`. It does not walk `chunks/` on disk and does
not mention `/Volumes/ClientDrive/secret-app/loom.lock`.

When the developer wants a machine-wide audit before cleaning up disk space,
they run `loom status --all --json` (or `loom gc --dry-run --json`). Now the
disconnected lockfile is checked and surfaced honestly instead of silently
dropped as stale:

```json
{
  "schema_version": 1,
  "ok": true,
  "command": "status",
  "data": {
    "scope": "global",
    "store": {
      "root": "/Users/dev/.loom/store/v1",
      "state": "ready",
      "state_detail": null,
      "schema_version": 1,
      "open_mode": "live_wal",
      "cache_budget_bytes": 21474836480
    },
    "workspace": null,
    "global": {
      "storage": {
        "catalog_chunk_bytes": {
          "status": "observed",
          "value": 4294967296,
          "source": "catalog_index"
        },
        "disk_chunk_bytes": {
          "status": "skipped",
          "value": null,
          "reason": "disk chunk walk not requested; run `loom verify` or `loom gc --dry-run` to reconcile on-disk blobs"
        }
      },
      "workspaces": [
        {
          "lockfile_path": "/work/compiler-next/loom.lock",
          "observation": { "status": "observed" },
          "retention": "live",
          "artifact_count": 2
        },
        {
          "lockfile_path": "/Volumes/ClientDrive/secret-app/loom.lock",
          "observation": {
            "status": "unreadable",
            "reason": "No such device or address (os error 6)"
          },
          "retention": "retained_conservatively",
          "artifact_count": 1
        }
      ]
    }
  },
  "warnings": [
    {
      "code": "loom::warning::unreadable_lockfile",
      "message": "could not read lockfile `/Volumes/ClientDrive/secret-app/loom.lock` (No such device or address (os error 6)); keeping its artifacts until Loom can check it",
      "path": "/Volumes/ClientDrive/secret-app/loom.lock",
      "reason": "No such device or address (os error 6)"
    }
  ],
  "error": null
}
```

#### 3. Previewing an Interrupted Sync (Exit Code `3`)

If an interrupted `loom sync` left a State 4 (ambiguous) journal in `journal/`,
`loom recover --dry-run --json` inspects the journal and target directory
identities under `LOCK_SH` without touching any directory or catalog row. It
returns the structured journal classifications inside `data` *and* sets
`ok: false` with `error.code = "loom::sync::ambiguous_recovery"` and exit code
`3`:

```json
{
  "schema_version": 1,
  "ok": false,
  "command": "recover",
  "data": {
    "dry_run": true,
    "store": {
      "root": "/Users/dev/.loom/store/v1",
      "state": "ready",
      "state_detail": null,
      "schema_version": 1,
      "open_mode": "live_wal",
      "cache_budget_bytes": 21474836480
    },
    "journals": [
      {
        "op_uuid": "0195c1e2-7c90-7000-8000-1a2b3c4d5e6f",
        "state": "ambiguous",
        "target_path": "/work/compiler-next/sdk",
        "snapshot_id": "snap_01JP8X7K2V9M4N6Q8R0S2T4V6W",
        "summary": "unexpected directory slot identities during cleaning_backup",
        "help": "All directories and snapshot `snap_01JP8X7K2V9M4N6Q8R0S2T4V6W` were preserved untouched. Inspect `/work/compiler-next/sdk`, recover files if needed via `loom checkout snap_01JP8X7K2V9M4N6Q8R0S2T4V6W <dir>`, then run `loom recover --ack-manual 0195c1e2-7c90-7000-8000-1a2b3c4d5e6f`."
      }
    ]
  },
  "warnings": [],
  "error": {
    "code": "loom::sync::ambiguous_recovery",
    "category": "ambiguous_recovery",
    "message": "ambiguous sync recovery state for operation `0195c1e2-7c90-7000-8000-1a2b3c4d5e6f`: unexpected directory slot identities during cleaning_backup",
    "help": "Inspect the affected directories manually, then run `loom recover --ack-manual 0195c1e2-7c90-7000-8000-1a2b3c4d5e6f`.",
    "op_uuid": "0195c1e2-7c90-7000-8000-1a2b3c4d5e6f",
    "path": "/work/compiler-next/sdk"
  }
}
```

A script or agent checking exit code `3` knows immediately that manual recovery
is required and has the exact `op_uuid`, `snapshot_id`, and `target_path`
without parsing English text.

#### 4. Policy Refusal on `--frozen` Drift (Exit Code `2`)

When CI runs a read or checkout with `--frozen` and `loom.toml` has drifted
from `loom.lock`, Loom refuses to proceed, exits with code `2`, and (when
`--json` is enabled) emits a structured error envelope with
`error.code = "loom::lockfile::drift"`, `error.category = "policy_refusal"`,
`error.path`, and `error.help` ("Run `loom lock` to update `loom.lock` from
`loom.toml`.").

### How RFC 0005 and RFC 0006 Divide the Work

RFC 0005 and [RFC 0006](0006-workspace-disk-accounting-and-cleanup-previews.md)
are companion Stage 1 proposals with a strict seam:

- **RFC 0005** owns the foundation every read surface shares: non-creating
  store-open semantics (`StoreOpenState`), the observation/uncertainty
  vocabulary (`ObservationStatus`, `LoomWarning`), workspace-scoped default
  visibility, bounded query tiers, the versioned `--json` envelope, and CLI
  exit codes.
- **RFC 0006** owns workspace disk accounting semantics and interactive cleanup
  UX on top of RFC 0005: checked-out file bytes vs. distinct stored chunks,
  strongest-other-holder partitioning, the disjoint chunk-set incidence matrix,
  manifest-to-lockfile-to-store drift lines, and multi-root union "what-if"
  cleanup previews.

Implementing RFC 0005 does not require deciding RFC 0006's terminal matrix
layout, and RFC 0006 does not invent its own store-open path, warning format,
or JSON envelope.

## Reference-Level Explanation

### 1. Non-Creating Store-Open Semantics (`StoreOpenState`)

All strictly read-only inspection paths MUST open the store through a single
shared entry point in `src/catalog.rs`:

```rust
pub struct ReadOnlyStore {
    pub paths: StorePaths,
    pub catalog: Catalog,
    pub schema_version: i32,
    pub open_mode: CatalogReadMode,
    _shared_lock: Option<SharedLock>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogReadMode {
    /// Opened with `SQLITE_OPEN_READ_ONLY`; committed-but-uncheckpointed WAL
    /// frames are visible.
    LiveWal,
    /// Opened with `file:<escaped>?immutable=1` on a read-only mount after
    /// verifying that no non-empty `catalog.sqlite-wal` exists.
    ImmutableNoWal,
}

#[derive(Debug)]
pub enum StoreOpenState {
    /// No Loom store files (`catalog.sqlite`, `lock`, `chunks/`, `snapshots/`,
    /// `journal/`) exist at `paths.root`.
    Absent,
    /// Some store state exists on disk, but `catalog.sqlite` is missing.
    /// Recovery path: `loom catalog rebuild`.
    IncompleteMissingCatalog {
        present_entries: Vec<String>,
    },
    /// `catalog.sqlite` exists, but `PRAGMA user_version` is `0`.
    /// Recovery path: `loom catalog rebuild`.
    UninitializedSchema,
    /// `catalog.sqlite` has `PRAGMA user_version > SCHEMA_USER_VERSION`.
    NewerSchemaVersion {
        found: i32,
        supported: i32,
        binary_version: String,
        binary_path: Option<PathBuf>,
    },
    /// `catalog.sqlite` could only be opened in immutable mode, and a
    /// non-empty `catalog.sqlite-wal` file is present on disk. Refusing to
    /// open prevents serving stale pre-WAL rows silently.
    ReadOnlyUncheckpointedWal {
        wal_path: PathBuf,
        wal_bytes: u64,
    },
    /// Catalog opened cleanly at a supported schema version.
    Ready(ReadOnlyStore),
}

pub fn open_store_readonly(paths: &StorePaths) -> Result<StoreOpenState>;
```

#### Non-Creation and Read-Consistency Invariants

`open_store_readonly` MUST uphold all of the following invariants:

1. **Zero filesystem mutations.** It MUST NEVER call `create_dir`,
   `create_dir_all`, `OpenOptions::create(true)`, `Catalog::open_writable`, or
   any write probe. If `paths.root` does not exist, it returns
   `Ok(StoreOpenState::Absent)` without creating `~/.loom` or `~/.loom/store/v1`.
2. **Existing-lock-only shared locking.** It calls
   `StorePaths::try_acquire_shared_existing()`. If `lock` exists, it holds
   `LOCK_SH` for the lifetime of `ReadOnlyStore`. If `lock` does not exist on
   disk, it does not create one. Read paths NEVER upgrade `LOCK_SH -> LOCK_EX`.
3. **No automatic startup recovery.** Inspection commands NEVER run
   `run_startup_recovery_if_needed`. Pending sync journals are observed and
   reported as data (and warnings if unreadable), never resolved as a side
   effect of reading.
4. **WAL-consistent read preference.** When `catalog.sqlite` exists,
   `open_store_readonly` opens it with `OpenFlags::SQLITE_OPEN_READ_ONLY` and a
   `5000 ms` busy timeout, then queries `PRAGMA user_version`:
   - `ver > SCHEMA_USER_VERSION` -> `Ok(StoreOpenState::NewerSchemaVersion { ... })`.
   - `ver == 0` -> `Ok(StoreOpenState::UninitializedSchema)`.
   - `1 <= ver <= SCHEMA_USER_VERSION` -> `Ok(StoreOpenState::Ready(...))` with
     `open_mode = CatalogReadMode::LiveWal`.
5. **Strict `?immutable=1` fallback.** Only if `SQLITE_OPEN_READ_ONLY` (or its
   initial `PRAGMA user_version` query) fails with SQLite `ErrorCode::ReadOnly`
   or `ErrorCode::CannotOpen` does `open_store_readonly` consider immutable
   mode. Before opening `file:<escaped>?immutable=1`, it checks
   `fs::metadata("<catalog>-wal")`:
   - If the `-wal` file exists and has `len() > 0`, it returns
     `Ok(StoreOpenState::ReadOnlyUncheckpointedWal { wal_path, wal_bytes })`
     rather than serving stale pre-WAL data.
   - If the `-wal` file is absent or `0` bytes, it opens with `?immutable=1`,
     applies the same `PRAGMA user_version` checks, and returns
     `Ok(StoreOpenState::Ready(...))` with
     `open_mode = CatalogReadMode::ImmutableNoWal`.
6. **JSON state taxonomy.** In `--json` payloads, `StoreOpenState` serializes
   to a stable `store.state` string plus optional `store.state_detail`:

| `StoreOpenState` variant | JSON `store.state` | JSON `store.state_detail` | Recommended user action |
| --- | --- | --- | --- |
| `Absent` | `"absent"` | `null` | Store not created yet; normal before first `lock`/`fetch`/`ingest` |
| `IncompleteMissingCatalog` | `"incomplete"` | `"missing_catalog"` | Run `loom catalog rebuild` |
| `UninitializedSchema` | `"incomplete"` | `"uninitialized_schema"` | Run `loom catalog rebuild` |
| `NewerSchemaVersion` | `"incompatible"` | `"newer_schema_version"` | Upgrade `loom` binary |
| `ReadOnlyUncheckpointedWal` | `"incompatible"` | `"readonly_uncheckpointed_wal"` | Checkpoint store on a writable mount before reading |
| `Ready` | `"ready"` | `null` | Ready for inspection |

#### Command Behavior Across `StoreOpenState`

Every inspection command uses `open_store_readonly` rather than hand-rolled
`exists_on_disk()` checks:

- **`loom status`**:
  - `Absent`: succeeds (`ok: true`, exit `0`), reporting `store.state = "absent"`
    and, when in a workspace, still inspecting local `loom.toml` / `loom.lock`
    with every artifact marked `cached: false`.
  - `IncompleteMissingCatalog`, `UninitializedSchema`: returns `ok: false`,
    exit `1`, structured error with `loom catalog rebuild` help.
  - `NewerSchemaVersion`, `ReadOnlyUncheckpointedWal`: returns `ok: false`,
    exit `2`, structured compatibility refusal with exact version/WAL detail.
- **`loom gc --dry-run`**:
  - `Absent`: succeeds (`ok: true`, exit `0`) with zero removals and
    `store.state = "absent"`.
  - `Incomplete*` -> exit `1`; `Incompatible*` -> exit `2`.
- **`loom recover --dry-run`**:
  - Calls `open_store_readonly` first so `store.state` is reported accurately
    even when `journal/` is absent.
  - `Absent`: succeeds (`ok: true`, exit `0`, empty `journals`).
  - `IncompleteMissingCatalog` / `UninitializedSchema`: STILL inspects
    `journal/*.loom-journal` on disk (because crash recovery journals live
    outside SQLite!) and reports both the journal classifications and the
    incomplete catalog state, warning that `loom catalog rebuild` is required
    before applying recovery.
  - `NewerSchemaVersion` / `ReadOnlyUncheckpointedWal`: exit `2`.
- **`loom verify`**:
  - Requires a `Ready` store to certify integrity.
  - `Absent` -> `ok: false`, exit `1` with `loom::store::not_found` (working
    default: reserves exit `2` for integrity, policy, or compatibility
    refusals).
  - `Incomplete*` -> exit `1`; `Incompatible*` -> exit `2`; digest, index,
    missing-blob, or corrupt-`.meta` mismatch -> exit `2`.

*(Note: `loom checkout` is a materialization command rather than pure
inspection, and its current `open_catalog_for_read` helper in `src/ops.rs`
tries `open_writable` before falling back to `open_readonly`. Updating
`checkout`'s read-only path to reuse `open_store_readonly` when `--offline` or
on a read-only store is a straightforward Stage 2 cleanup so no read path in
Loom ever falls back to `?immutable=1` past an uncheckpointed WAL.)*

---

### 2. Observation Status and Uncertainty Vocabulary

Every field in an inspection report whose value can be missing, estimated,
unreadable, skipped, or untested uses a shared observation type:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationStatus {
    /// Directly read and verified from the authoritative source for this query.
    Observed,
    /// Derived from an index or secondary source without full reconciliation.
    Estimated,
    /// Target exists or is registered, but reading or parsing failed.
    Unreadable,
    /// Intentionally not checked due to command scope or flags.
    Skipped,
    /// Requires a write or environment probe that this command does not run.
    NotTested,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Observation<T> {
    pub status: ObservationStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<ObservationSource>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationSource {
    CatalogIndex,
    DiskWalk,
    Lockfile,
    Manifest,
    Journal,
}
```

#### Semantics Rules

1. **Never substitute `0` or `false` for uncertainty.** If a lockfile cannot be
   read (`EIO`, `EACCES`, disconnected mount) or fails TOML parsing, its
   observation MUST be `Unreadable` with a non-empty `reason`, never silently
   classified as `Stale` or omitted.
2. **Distinguish catalog totals from disk totals.** `catalog_chunk_bytes`
   computed from `SUM(DISTINCT map_chunks.length)` is `Observed` with
   `source: "catalog_index"`. If a caller needs total bytes on disk including
   possible orphan blobs from an interrupted write, `disk_chunk_bytes` is either
   `Observed` with `source: "disk_walk"` (when `chunks/` was enumerated) or
   `Skipped` with `value: null` and a clear `reason` (when bounded query mode
   skipped the disk walk).
3. **Reserve `NotTested` for write-dependent or unexecuted probes.** Passive
   inspection commands (such as future `loom doctor` without `--probe`) report
   CoW cloning support or case-sensitivity checks as `NotTested`, never
   guessing from OS name alone.
4. **Preserve human/agent parity.** Terminal renderers MUST display non-`Observed`
   states explicitly (for example `[unreadable]`, `(catalog index; disk not
   scanned)`, or `not tested`) using the same underlying `ObservationStatus`.

---

### 3. Library-Level Inspection API and Structured Warnings

#### Zero Unsolicited `stderr` Writes

All Loom library inspection functions MUST obey the following rule:

- Library functions NEVER call `eprintln!`, `println!`, `dbg!`, or write to
  `stdout`/`stderr` directly.
- Every inspection entry point returns a typed `InspectionOutcome<T>` (or
  accepts a `&mut WarningCollector` and returns `InspectionOutcome<T>`) carrying
  both the serializable report payload and the exact warnings encountered while
  producing it:

```rust
#[derive(Debug, Clone, Serialize)]
pub struct InspectionOutcome<T> {
    pub data: T,
    pub warnings: Vec<LoomWarning>,
}
```

#### Deterministic Warning Capture (Fixing the `thread_local!` Gap)

Today, `src/diag.rs` routes `LoomWarning` events through a `thread_local!`
`SCOPED_WARNING_SINK` (`with_warning_sink`) with a process-wide
`DEFAULT_WARNING_HANDLER` installed by `src/main.rs` to print warnings to
`stderr`. That works for single-threaded CLI runs, but has two weaknesses for
structured inspection:

1. In `--json` mode, installing a default `stderr` handler causes warnings to
   leak to `stderr` unless suppressed, splitting diagnostics across two streams.
2. Any read path that uses `rayon` worker threads (such as future parallel
   `loom verify` or parallel tree checks) emits warnings on worker threads that
   do not inherit the caller's `thread_local!` sink, silently routing them to
   the process fallback handler instead of the report's `warnings` array.

To solve both cleanly:

- Inspection functions accept an explicit `&WarningCollector` (backed by a
  `Mutex<Vec<LoomWarning>>`) so parallel `rayon` worker-thread safety is
  compile-time visible and all workers record into the same report
  deterministically. `with_warning_sink` remains only for legacy/mutator paths.
- Before returning `InspectionOutcome<T>`, warnings are sorted deterministically
  (by `(code, path, op_uuid, message)`) when produced from parallel work so
  `--json` output is reproducible.
- The CLI installs the `stderr` default warning handler *only* in human mode.
  In `--json` mode, all warnings are captured into the envelope's `warnings`
  array, leaving `stderr` empty on normal execution and structured errors.

#### Stable `LoomWarning` Serialization

`LoomWarning` in `src/diag.rs` gains `#[derive(Serialize)]` (or converts into a
stable `SerializedWarning`) with an explicit `code` matching Loom's `loom::...`
namespace:

| `LoomWarning` variant | JSON `code` | Structured fields |
| --- | --- | --- |
| `DroppedSyncMetadata` | `loom::warning::dropped_sync_metadata` | `class`, `rel_path`, `detail` |
| `UnreadableLockfile` | `loom::warning::unreadable_lockfile` | `path`, `reason` |
| `CorruptLockfile` | `loom::warning::corrupt_lockfile` | `path`, `reason` |
| `UnreadableJournal` | `loom::warning::unreadable_journal` | `path`, `reason` |
| `ReadOnlyStoreSkippedRecovery` | `loom::warning::readonly_store_skipped_recovery` | *(none)* |
| `StartupRecoveryApplied` | `loom::warning::startup_recovery_applied` | `op_uuid`, `target`, `summary` |

Every serialized warning object MUST include at least `code` and `message`
(the same plain-language message rendered in human output), plus any
variant-specific structured fields.

#### Typed Report Structs for Existing Read Commands

Every existing read command's report type derives `Serialize` and uses exact
integer byte counts (`u64`), canonical RFC 0001 digests (`blake3:<64-hex>`),
and canonical `snap_<ULID>` IDs:

- **`loom status`**: Migrates from the flat global `StoreStatusReport` in
  `src/retention.rs` to a scoped `StatusReport` carrying:
  - `scope`: `"workspace"`, `"store_summary"`, or `"global"`
  - `store`: `StoreSummary` (`root`, `state`, `state_detail`, `schema_version`,
    `open_mode`, `cache_budget_bytes`, plus aggregate tier totals in
    `"store_summary"` scope)
  - `workspace`: `Option<WorkspaceStatus>` (populated when a workspace manifest
    or lockfile is in scope; extended additively by RFC 0006 for overlap
    partitions and drift lines)
  - `global`: `Option<GlobalStoreStatus>` (populated only when `--all` requests
    `"global"` scope: catalog/disk storage observations, Tier 1 pins, Tier 2
    workspaces with explicit `ObservationStatus`, Tier 3 cache entries, and sync
    journal summaries including unreadable journals)
- **`loom gc` / `loom gc --dry-run`**: Wraps `ExtendedGcReport` with `store`
  summary, `dry_run: bool`, `disk_reconciliation: Observation<DiskReconciliation>`
  (distinguishing catalog-reachable removals from orphan chunks on disk), and
  exact Tier 1/2/3 counts and byte totals.
- **`loom recover` / `loom recover --dry-run`**: Returns `RecoverReport`
  containing `dry_run: bool`, `store` summary, and
  `journals: Vec<RecoveryJournalEntry>` (each with `op_uuid`, `state` in
  `{"original_intact", "restore_backup", "finalize_stage",
  "resume_backup_cleanup", "ambiguous"}`, `target_path`, `snapshot_id`,
  `summary`, and optional `help`).
- **`loom unpin` / `loom unpin --dry-run`**: Returns `UnpinReport` (defined in
  RFC 0006) containing `dry_run: bool`, `store` summary, target pin details,
  and chunk-impact counts.
- **`loom verify`**: Returns `VerifyReport` containing `store` summary,
  `objects_checked`, `chunks_checked`, `meta_files_checked`, and
  `tree_edges_checked` / `map_chunks_checked`, or on failure a structured
  `ErrorDetail` pinpointing the failing object, chunk digest, index table, or
  `.meta` path.

---

### 4. Workspace-Scoped Defaults and Visibility Rules

Inspection commands that can operate either on a project workspace or on the
entire store (starting with `loom status`) follow deterministic scope
resolution:

1. If `--all` is passed -> **`global`** scope.
2. Else if `--manifest <path>` is passed -> **`workspace`** scope rooted at
   that manifest's directory (errors if `<path>` does not exist).
3. Else walk upward from the current working directory to the nearest enclosing
   `loom.toml` or `loom.lock`, **stopping at a `.git` boundary** (a directory
   containing `.git`, file or folder, is checked and traversal stops there so a
   stray parent manifest never hijacks an unrelated repository or worktree) ->
   **`workspace`** scope rooted at that enclosing directory. This upward
   discovery rule applies consistently across `status`, `lock`, `fetch`, and
   `checkout`.
4. Else -> **`store_summary`** scope (for example, running `loom status` in
   `$HOME` outside any project): returns store state, aggregate tier totals,
   and concise attention counts without enumerating individual project paths or
   pin names, along with a hint to pass `--all` for the full store inventory.

#### Workspace Privacy Guarantee (Strict Human / `--json` Parity)

Human terminal output and `--json` obey the exact same visibility boundary
(held as a provisional working default for Stage 2 dogfooding). When running
without `--all` (`"workspace"` or `"store_summary"` scope):

- Neither human output nor `--json` enumerates filesystem paths of other
  repositories from `lockfile_roots`.
- Neither human output nor `--json` lists unrelated Tier 1 pin names, unrelated
  Tier 3 `source_summary` URLs/paths, or unrelated `journal/` target paths.
- Unreadable lockfiles belonging to *other* repositories are not read during a
  workspace-scoped query, so they neither stall the query on a hung network
  mount nor leak their paths into `warnings`.
- If the workspace shares chunks with other local roots (as surfaced by RFC
  0006), workspace scope reports aggregate counts and byte totals (e.g.,
  `"shared with 2 other protected roots; run \`loom status --all\` to list"`)
  without naming external projects or pins unless `--all` is explicitly passed.

Commands that are inherently store-wide (`loom verify`, `loom gc`,
`loom recover`) always operate in **`global`** scope because their answers
depend on store-wide reachability or pending store journals.

---

### 5. Versioned `--json` Envelope and Structured Errors

`--json` is registered as a global `clap` flag (`#[arg(long, global = true)]`)
so both `loom --json status` and `loom status --json` work. In
`schema_version = 1`, `--json` is supported on:

- `loom status` (and alias `loom cache`)
- `loom verify`
- `loom gc` (both `--dry-run` and apply, distinguished by `data.dry_run`)
- `loom recover` (both `--dry-run` and apply, distinguished by `data.dry_run`)
- `loom unpin` (both `--dry-run` and apply, distinguished by `data.dry_run`)

Invoking `--json` on mutators whose v1 JSON schemas are not yet defined
(`lock`, `fetch`, `checkout`, `sync`, `ingest`, `pin`, `catalog rebuild`) fails
cleanly with an explicit unsupported-command error rather than silently
emitting human prose. CLI argument parse errors from `clap` (such as unknown
flags) continue to print `clap`'s standard usage message to `stderr` and exit
with status `2` (working default).

Every command supporting `--json` writes exactly one UTF-8 JSON object to
`stdout` terminated by a newline:

```json
{
  "schema_version": 1,
  "ok": true,
  "command": "status",
  "data": { ... },
  "warnings": [ ... ],
  "error": null
}
```

#### Envelope Field Contract

| Field | Type | Contract |
| --- | --- | --- |
| `schema_version` | `u32` (integer) | Always `1` for this contract. |
| `ok` | `bool` | `true` iff the command completed with exit code `0`. |
| `command` | `string` | Canonical subcommand identifier (e.g., `"status"`, `"gc"`, `"recover"`, `"verify"`). Command aliases normalize to the canonical name (`loom cache --json` emits `"command": "status"`). |
| `data` | `object \| null` | Command-specific report payload. Always an object when `ok == true`. Usually `null` when `ok == false`, EXCEPT when partial structured findings are the reason for failure (such as `recover --dry-run` discovering a State 4 journal, or `verify` reporting what failed). |
| `warnings` | `array<Warning>` | Always present (empty array `[]` when there are none), even when `ok == false`. |
| `error` | `ErrorDetail \| null` | Always `null` when `ok == true`; always a populated `ErrorDetail` object when `ok == false`. |

#### `ErrorDetail` Schema

```rust
#[derive(Debug, Clone, Serialize)]
pub struct ErrorDetail {
    /// Stable diagnostic code matching `LoomError`'s `miette::Diagnostic` code
    /// (for example `"loom::lockfile::drift"` or `"loom::catalog::newer_schema"`).
    pub code: String,
    /// Coarse category aligned with CLI exit codes.
    pub category: ErrorCategory,
    /// Human-readable error message (`Display` of `LoomError`).
    pub message: String,
    /// Optional actionable next step (`Diagnostic::help`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    /// Affected local path, if applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Affected artifact or pin name, if applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    /// Affected sync operation UUID, if applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub op_uuid: Option<String>,
    /// Store open state when the error originated while opening the store.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store_state: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCategory {
    General,
    Io,
    PolicyRefusal,
    Integrity,
    Compatibility,
    AmbiguousRecovery,
}
```

#### Serialization Rules

- **Exact integers for bytes and counts:** Byte quantities are always JSON
  integers (`u64`), never pre-formatted strings like `"2.4 GiB"`. Human unit
  formatting belongs strictly to terminal/UI renderers.
- **Canonical identifiers:** Digests use RFC 0001 canonical prefixes
  (`blake3:<64-lowercase-hex>`, `sha256:<64-lowercase-hex>`). Snapshot IDs use
  `snap_<ULID>`.
- **Path encoding:** Paths serialize as UTF-8 strings (`Path::to_string_lossy`
  only as a fallback on non-UTF-8 OS paths; if lossy conversion occurs, a
  warning or lossy indicator is recorded rather than silently panicking).
- **Schema evolution (`schema_version = 1`):**
  - Adding new optional fields to `data`, `warnings[]`, or `ErrorDetail`, or
    adding new enum values in clearly documented open sets (such as new
    `LoomWarning` codes), is permitted within `schema_version = 1`.
  - Removing or renaming existing fields, changing field types, changing the
    envelope top-level keys, or changing existing exit-code meanings requires
    incrementing `schema_version` to `2`.

---

### 6. CLI Exit-Code Table

Loom's CLI replaces the current catch-all exit code `1` with a four-value exit
table that applies identically in human mode and `--json` mode:

| Exit Code | Meaning | `ErrorCategory` | Concrete `LoomError` Variants & Conditions |
| --- | --- | --- | --- |
| **`0`** | Success | *(none)* | Command completed cleanly (including `loom status` and `loom gc --dry-run` on an `Absent` store, and `loom recover --dry-run` when all pending journals are States 1–3). |
| **`1`** | General, I/O, or store-incomplete error | `general`, `io` | `Io`, `Network`, `NotFound`, `Catalog` (generic SQLite error), `StoreOpenState::IncompleteMissingCatalog`, `StoreOpenState::UninitializedSchema`, `UnindexedMeta`, `InvalidIdentifier`, `InvalidRef`, `RecipeInvalid`, `TargetExists`, `InsufficientSpace`, `QuiescenceViolation`, `PinAlreadyExists`. |
| **`2`** | Policy, integrity, or compatibility refusal | `policy_refusal`, `integrity`, `compatibility` | `LockfileDrift` (including `--frozen` mismatch), `OfflineMiss` (`--offline` cache miss), `AmbiguousRef` (pin vs. `loom.lock` collision), `PlatformIncompatible`, `ArchiveViolation`, `SyncPrecondition`, `Projection`, `BareSymlinkCheckout`, `SymlinkInvalid`, `DigestMismatch`, `BlobNotFound`, `Wire`, `StoreOpenState::NewerSchemaVersion`, `StoreOpenState::ReadOnlyUncheckpointedWal`. |
| **`3`** | Ambiguous sync recovery (State 4) | `ambiguous_recovery` | `AmbiguousRecovery` (from `loom recover`, `loom recover --dry-run`, or startup recovery blocking a mutator). |

To support this mapping without string-matching error messages, `LoomError` in
`src/error.rs` MUST split the typed store-open failures out of
`LoomError::Catalog(String)` into dedicated variants:

- `LoomError::StoreIncomplete { root: PathBuf, reason: String }` (`loom::store::incomplete`) -> exit `1`
- `LoomError::StoreSchemaTooNew { found: i32, supported: i32, binary_version: String, binary_path: Option<PathBuf> }` (`loom::store::schema_too_new`) -> exit `2`
- `LoomError::StoreReadOnlyWal { catalog_path: PathBuf, wal_path: PathBuf, wal_bytes: u64 }` (`loom::store::readonly_wal`) -> exit `2`

Every `LoomError` implements `exit_code(&self) -> u8` and
`to_error_detail(&self) -> ErrorDetail` in one place (`src/error.rs`) so human
mode, `--json` mode, and exit status can never diverge.

---

### 7. Bounded Query Discipline

Inspection commands MUST declare and enforce which of three query tiers they
execute so routine workspace reads stay fast as a store grows over months:

| Query Tier | Commands | Allowed I/O | Forbidden I/O |
| --- | --- | --- | --- |
| **Tier A: Workspace-bounded** | `loom status` (in a workspace), future `loom inspect`, `loom ls`, `loom diff` | Read workspace `loom.toml` / `loom.lock`; indexed SQLite queries over `snapshots`, `snapshot_maps`, `map_chunks`, `pins`, `lockfile_roots`, `tree_edges` for the requested root(s); targeted `BlobStore::contains` only if verifying cache presence for specific referenced chunks when requested. | `LooseBlobStore::list_all()`, walking `chunks/`, reading chunk file payloads, reading unrelated `loom.lock` files on disk, reading `snapshots/*.meta`. |
| **Tier B: Global catalog** | `loom status --all`, future `loom doctor` (passive) | Full SQLite table scans (`snapshots`, `snapshot_maps`, `map_chunks`, `pins`, `lockfile_roots`); reading registered `loom.lock` files on disk; listing & reading `journal/*.loom-journal`. | `LooseBlobStore::list_all()`, statting every blob in `chunks/`, reading chunk payloads. |
| **Tier C: Full-disk reconciliation** | `loom verify`, `loom gc`, `loom gc --dry-run` (reconciling orphans), opt-in `loom status --all --reconcile-disk` | Tier B + `LooseBlobStore::list_all()`, `snapshots/*.meta` verification, and (for `verify` only) streaming BLAKE3 verification of every chunk blob. | Writing or creating any file in read-only commands. |

#### Accounting Without Walking `chunks/`

In `src/retention.rs` today, `store_status` computes
`total_physical_chunk_bytes` by calling `blob_store.list_all()?` and running
`fs::metadata` on every file in `chunks/`. Yet `map_chunks` in `catalog.sqlite`
already stores the exact verified `length` of every chunk referenced by any
snapshot.

Under this RFC:

- **Tier A and Tier B queries** compute stored chunk bytes from `map_chunks` in
  SQLite (`DISTINCT chunk_digest -> length`), reporting them as
  `catalog_chunk_bytes` with `status: "observed", source: "catalog_index"`.
  They report `disk_chunk_bytes` as `status: "skipped"` unless disk
  reconciliation was explicitly requested.
- **Tier C queries** (`verify`, `gc`, `gc --dry-run`, or explicit
  `--reconcile-disk`) enumerate `chunks/` via `BlobStore::list_all()` to detect
  orphan blobs (for example, chunks left behind by a killed `loom ingest`
  before SQLite committed) and missing blobs (corrupted or externally deleted
  chunk files), reporting `disk_chunk_bytes` as `status: "observed", source:
  "disk_walk"`.

This keeps `loom status` inside a workspace strictly proportional to the
workspace's own `loom.lock` artifacts and indexed SQLite rows, rather than the
total number of loose files on disk across months of Tier 3 caches.

#### Cache-Presence Check in Workspace Status

In workspace scope, answering "is locked artifact `acme-sdk` cached locally?"
checks whether `catalog.sqlite` has a snapshot matching `locked.output.tree_digest`
with a complete `snapshot_maps` entry set. Checking `BlobStore::contains` for
every chunk of a 50,000-chunk artifact on every `loom status` would reintroduce
unbounded `stat` storms; therefore:

- Default workspace `loom status` reports `cached` from the catalog index
  (`source: "catalog_index"`), noting honestly that chunk files were not
  individually statted or re-hashed.
- `loom verify` (and future `loom inspect --check-blobs`) performs on-disk blob
  presence and BLAKE3 verification (`source: "disk_walk"`).

---

### 8. Boundary with RFC 0006 and Downstream Inspection RFCs

| Concern | Owning RFC |
| --- | --- |
| `StoreOpenState`, `open_store_readonly`, WAL/immutable read rules | **RFC 0005** |
| `ObservationStatus`, `Observation<T>`, serializable `LoomWarning`, `WarningCollector` | **RFC 0005** |
| Workspace-scoped default vs. `--all` visibility rule | **RFC 0005** |
| Versioned `--json` envelope (`schema_version = 1`), `ErrorDetail`, exit codes `0`/`1`/`2`/`3` | **RFC 0005** |
| Bounded query tiers (Tier A / B / C) | **RFC 0005** |
| Workspace-first `loom status` disk accounting (checked-out bytes, strongest-other-holder partition, overlap incidence matrix, drift lines, multi-root "what-if" cleanup preview) | **RFC 0006** |
| `loom inspect`, `loom ls`, Merkle-folded `loom diff`, `loom config check\|schema` | Idea: `browsing-and-comparing-artifact-trees` |
| Passive `loom doctor`, opt-in `--probe`, `loom sync --check`, format compatibility matrix | Idea: `filesystem-readiness-and-store-compatibility` |
| Daemonless browser explorer (`loom explore`) | Idea: `interactive-local-store-explorer` |

#### Explicit Non-Goals

- **No shadow database or second catalog.** All indexed inspection reads come
  directly from `catalog.sqlite`, `loom.toml`, `loom.lock`, and
  `journal/*.loom-journal`.
- **No background daemon or RPC protocol.** Inspection runs in-process over
  direct filesystem and SQLite reads, preserving `ax:portability-and-reality-first`.
- **No implicit mutation during reads.** Read commands never fetch remote
  artifacts, write `lockfile_roots`, update `usage` LRU timestamps, run auto-GC,
  or apply startup sync recovery.

## Drawbacks

1. **JSON schema maintenance burden.** Publishing `schema_version = 1` means
   field renames and structural refactors in report structs must either remain
   backward-compatible or bump `schema_version`, slowing casual CLI tweaks.
2. **Error taxonomy rigor.** Splitting typed store-open errors out of
   `LoomError::Catalog(String)` and keeping `exit_code()` accurate across new
   error variants adds review discipline to every future subsystem.
3. **Subtlety between catalog bytes and disk bytes.** Showing
   `catalog_chunk_bytes` while marking `disk_chunk_bytes` as `skipped` on
   routine status is more honest than silently omitting orphan blobs, but it
   introduces a distinction users may not expect until they encounter an
   interrupted `ingest`. Clear wording in human output ("stored chunks indexed
   in catalog; run `loom verify` or `loom gc` to check for unreferenced files on
   disk") mitigates this.
4. **Workspace scoping hides global issues until requested.** A developer who
   only runs workspace-scoped `loom status` will not see a disconnected lockfile
   belonging to another repository until they run `loom status --all` or `loom
   gc --dry-run`. That tradeoff is intentional to protect privacy and focus,
   though pending *store-wide* State 4 sync journals affecting the current
   workspace (or blocking mutators) still warrant a concise notice.

## Rationale and Alternatives

### Alternative 1: Keep CLI Human-Only; Require Machine Callers to Link the Rust Crate

- **Best case for this alternative:** Rust callers get compile-time typed
  structs without Loom committing to a serialized JSON wire format at Stage 1,
  avoiding schema versioning altogether.
- **Why rejected:** Most real consumers of Loom inspection cannot link a Rust
  crate: VS Code extensions (TypeScript), shell scripts, CI pipelines, browser
  visualizations, and LLM coding agents all invoke the `loom` binary. Without a
  first-class `--json` contract, those callers scrape human stdout, breaking on
  wording changes and losing `ObservationStatus` distinctions.

### Alternative 2: Always Return Global Store State in `--json` and Let Callers Filter

- **Best case for this alternative:** One query path and one uniform `StatusReport`
  shape regardless of working directory; callers that want everything never need
  to pass `--all`.
- **Why rejected:** Dumping every registered `loom.lock` path, pin name, and
  Tier 3 source URL into a workspace-scoped agent leaks unrelated local
  repositories and private paths into prompts and CI logs. It also forces every
  workspace check to stat and parse every other project's `loom.lock` on disk,
  turning a local read into a global I/O operation that can stall on unrelated
  external drives.

### Alternative 3: Add a Shadow Summary Database or Background Daemon for Instant Disk Totals

- **Best case for this alternative:** A daemon watching `chunks/` or a cached
  summary table could return physical disk totals instantaneously without
  walking `chunks/`.
- **Why rejected:** A daemon violates `ax:portability-and-reality-first`, and a
  separate summary database creates a second source of truth that drifts after
  crashes or external file deletions. Using `map_chunks` in `catalog.sqlite` for
  Tier A/B reads and explicit `BlobStore::list_all()` for Tier C audits gives
  fast, honest answers with zero shadow state.

### Alternative 4: Emit Errors on `stderr` Even Under `--json`

- **Best case for this alternative:** Matches classic Unix separation where
  `stdout` carries data only on exit `0` and `stderr` carries diagnostics.
- **Why rejected:** Every agent, editor plugin, and CI script calling
  `loom ... --json` wants to parse one JSON document and inspect `ok`,
  `warnings`, `data`, and `error` uniformly, especially for commands like
  `loom recover --dry-run --json` where exit code `3` carries essential
  structured `data` alongside `error`. Keeping both success and failure inside
  one JSON envelope on `stdout` eliminates dual-stream parsing and guarantees
  warnings collected before an error are never lost.

### Alternative 5: Silently Create an Empty Store on Read

- **Best case for this alternative:** Eliminates `StoreOpenState::Absent` and
  lets every command assume `catalog.sqlite` and `lock` exist.
- **Why rejected:** Directly violates `ax:inspection-preserves-state`. Running
  `loom status` in a read-only container, on an unmounted path, or with a typo
  in `--store /tmp/wrong-dir` would silently create empty directory trees and
  SQLite WAL files.

## Prior Art

- **Cargo (`cargo metadata --format-version 1`, `--message-format=json`):**
  Demonstrates the durability of explicit integer schema versioning and
  structured machine output separated from human terminal polish.
- **Git (`git status --porcelain=v2`):** Separates stable machine-readable
  inspection contracts from evolving human output while keeping default status
  oriented on the current repository.
- **Rust `miette` diagnostic codes:** Loom's `LoomError` already defines
  namespaced `loom::...` codes and `help` strings via `miette::Diagnostic`;
  exposing those exact codes in `ErrorDetail` avoids maintaining a second error
  registry.
- **Existing Loom foundations:** `StorePaths::try_acquire_shared_existing`,
  `Catalog::open_readonly_consistent`, and `LoomWarning` in `src/catalog.rs`
  and `src/diag.rs` already prove the non-creating read mechanics on macOS,
  Linux, and Windows; this RFC turns those internal helpers into a cohesive
  public contract.

## Unresolved Questions

Design decisions settled for Stage 2 (`accepted`):

- **`--json` command boundary (Decision):** Global `--json` is accepted on
  `status`, `verify`, `gc`, `recover`, and `unpin` both with and without
  `--dry-run` (same typed report structs with `dry_run: bool`); other mutators
  reject `--json` cleanly until their schemas are designed.
- **Workspace discovery (Decision):** Walk upward from CWD to the nearest
  enclosing `loom.toml` / `loom.lock`, stopping at a `.git` boundary,
  consistently across `status`, `lock`, `fetch`, and `checkout`.
- **Working defaults held for Stage 2 dogfooding:**
  - Strict human/`--json` visibility parity (without `--all`, neither surface
    enumerates other repos or pins; outside a workspace, both show
    `store_summary` + `--all` hint).
  - Standard `clap` CLI parse errors (`stderr` + exit `2`) under `--json`.
  - `loom verify` on an `Absent` store exits `1` (`loom::store::not_found`).
  - Explicit `&WarningCollector` parameter on read/accounting functions for
    compile-time `rayon` safety (`with_warning_sink` retained for legacy
    mutators).

Remaining Stage 2 empirical check:

1. **SQLite query latency at scale (500 snapshots / 200,000 chunks):**
   Benchmark Tier A workspace queries and Tier B global queries during Stage 2
   PER and add a rebuildable catalog index only if Tier A exceeds 100 ms.

## Future Possibilities

- **RFC 0006 (`Workspace Disk Accounting and Interactive Cleanup Previews`):**
  Extends `StatusReport.workspace` and `StatusReport.global` additively with
  checked-out file bytes, strongest-other-holder chunk partitions, disjoint
  overlap matrices, manifest/lockfile drift, and union-based cleanup previews.
- **Tree browsing and comparison (`loom inspect`, `loom ls`, `loom diff`,
  `loom config check|schema`):** Plugs directly into `open_store_readonly`,
  Tier A bounded queries, `ObservationStatus`, and the `schema_version = 1`
  JSON envelope.
- **Filesystem readiness (`loom doctor`, `loom doctor --probe`, `loom sync
  --check`):** Uses `ObservationStatus::NotTested` for passive capability
  reporting and promotes fields to `Observed` only when `--probe` is explicitly
  requested.
- **Daemonless browser explorer (`loom explore`):** Embeds the exact
  `schema_version = 1` report JSON inside self-contained static HTML exports so
  browser instruments and CLI `--json` share one data model with zero drift.


