---
stage: available
axioms:
  - explicit-durability-boundaries
  - inspection-preserves-state
  - shared-legible-truth
---

# RFC 0006: Workspace Disk Accounting and Interactive Cleanup Previews

## Summary

Redesign `loom status` (and its alias `loom cache`), `loom gc --dry-run`, and
`loom unpin --dry-run` around a single, exact set-theoretic retention model
(`RetentionAnalysis`) shared across the CLI, versioned `--json` reports
(RFC 0005), and the browser explorer (Study 1). Instead of flattening shared
content-addressed storage into misleading per-project totals or dumping every
global snapshot on every run, Loom:

1. Establishes a five-quantity accounting vocabulary separating *files if
   checked out*, *distinct stored chunks*, a strict three-way disjoint
   partition by strongest other holder (*shared with other protected roots*,
   *shared only with cache*, *only used here*), *newly eligible bytes on union
   drop* (`newly_eligible(S)`), and an explicit caveat about OS block
   allocation and copy-on-write (CoW) checkouts.
2. Makes `loom status` workspace-first when run inside a project containing
   `loom.toml` or `loom.lock`, surfacing three-way drift between manifest,
   lockfile, and local store, with `loom status --all` as the global drill-down
   featuring a disjoint chunk-set incidence matrix with deterministic column
   capping.
3. Adds non-destructive multi-root "what-if" cleanup previews anchored on
   `loom gc` (`loom gc --dry-run --what-if-drop <root>...` in both human and
   `--json` modes, read-only `loom gc --interactive` / `-i` terminal selector
   that evaluates root unions in memory and emits copyable CLI commands rather
   than mutating files, plus `loom unpin --dry-run` and enriched `loom gc
   --dry-run`), keeping `loom status` purely descriptive.
4. Surfaces truthful retention context: unreadable or corrupt lockfiles
   retained conservatively, damaged sync journals blocking cleanup, optional
   pin reasons (`loom pin --reason "..."`), and advisory *last recorded
   checkout* timestamps without ever claiming a workspace is unused or
   auto-expiring explicit pins.

## Motivation

Consider a developer returning to their laptop after a month away from a
compiler project. Their SSD is short on space, and `~/.loom/store/v1/` holds
`5.82 GiB` of chunk data across four active roots:

- `compiler-main` (`~/src/compiler-main/loom.lock`, Tier 2 live workspace)
  references `sdk-2.4` and `bench-fixtures`.
- `compiler-next` (`~/src/compiler-next/loom.lock`, Tier 2 live workspace)
  references the same `sdk-2.4` plus `next-fixtures`.
- `release-2.3-sdk` (Tier 1 explicit pin) shares `1.40 GiB` of common LLVM
  core chunks with both workspaces and holds `220 MiB` of older binaries.
- Tier 3 cache holds superseded remote recipe snapshots (`180 MiB` of chunks
  still shared with `compiler-main`, plus `640 MiB` of unshared cache).
- Meanwhile, `~/src/compiler-main/loom.toml` has been edited on a feature
  branch since `loom.lock` was last written, and a fifth workspace's lockfile
  on a permissions-restricted or corrupt path cannot be parsed.

When the developer asks "where did my disk space go, and what happens if I
clean up?", they are actually asking four distinct questions:

1. **Checkout footprint:** How large are the files if I materialize this
   workspace?
2. **Stored dependency footprint:** How many distinct chunk bytes does this
   workspace depend on inside `~/.loom/store/v1/`, after deduplication within
   its own files and artifacts?
3. **Retention overlap:** Which of those chunks are held by another project or
   explicit pin, which are shared only with evictable Tier 3 cache, and which
   are exclusive to this root?
4. **Combined cleanup effect:** If I drop protection on *both* `compiler-main`
   and `compiler-next` together, what actually becomes eligible for `loom gc`?

In this scenario, `compiler-main` has `300 MiB` of exclusive chunks and
`compiler-next` has `700 MiB` of exclusive chunks, while the two workspaces
alone share `2.42 GiB` of `sdk-2.4` chunks. Dropping `compiler-main` alone
makes only `300 MiB` immediately eligible for deletion (and demotes `180 MiB`
to Tier 3 cache). Dropping `compiler-next` alone makes only `700 MiB` eligible.
Dropping **both together** unlocks **`3.40 GiB`** immediately, while `1.40 GiB`
still stays protected because of the `release-2.3-sdk` pin.

### Why today's `loom status` falls short

Today's `store_status` in `src/retention.rs` and `Command::Status` in
`src/main.rs` already honor read-only inspection (`try_acquire_shared_existing`
and `Catalog::open_readonly_consistent`) and detect unreadable lockfiles and
damaged sync journals, but they break down on every one of the four questions
above:

1. **Global dump instead of workspace orientation.** `Command::Status` accepts
   no flags and always prints every Tier 1 pin, every Tier 2 workspace, and
   every Tier 3 snapshot on the machine. Running `loom status` inside
   `compiler-main` buries the current project and shows zero information about
   drift between `loom.toml`, `loom.lock`, and the local store.
2. **Blurred two-column accounting.** Each row prints only `files`
   (`logical_bytes`) and `only here` (`unique_reclaimable_bytes`). It omits
   *distinct stored chunks* completely, so intra-workspace deduplication is
   invisible. Worse, `store_status` computes `global_chunk_holders` by counting
   Tier 1 pins, Tier 2 workspaces, and Tier 3 cache entries in one flat map. If
   a chunk is held by `compiler-main` and by a superseded Tier 3 cache
   snapshot, `global_chunk_holders` equals `2`, so `compiler-main` reports
   `0 B` in `only here` for those `180 MiB` even though no other protected root
   depends on them.
3. **Opaque tier totals and hidden partial staleness.** The summary line prints
   `Pins: X | Workspaces: Y | Cache: Z` using tier-precedence subtraction
   (`t2 \ t1`, `t3 \ (t1 U t2)`) without explaining why `Workspaces` omits
   chunks shared with `Pins`. In addition, when a `loom.lock` on disk still
   references one artifact while dropping another, `store_status` puts that
   workspace in `live_ws_snaps` and skips it when building `stale_ws_paths`,
   hiding the stale artifact rows until `loom gc` runs.
4. **No multi-root preview and unnecessary full-disk statting.** Neither
   `loom status` nor `loom unpin` can preview dropping one pin or a combination
   of roots. Meanwhile `store_status` calls `blob_store.list_all()` and stats
   every loose chunk file in `chunks/` on every invocation, even though
   `map_chunks.length` already records the exact payload byte length of every
   catalog-referenced chunk.
5. **Missing human memory.** Pins have no optional reason string, and `usage`
   timestamps (`usage.last_used_at`) are never surfaced to help the developer
   distinguish a pin they created yesterday from one untouched for months.

### Rigor-shaped intuition over dumbed-down summaries

The tempting shortcut in disk-usage UIs is to divide shared bytes fractionally
across projects (for example, attributing half of the `2.42 GiB` SDK to
`compiler-main` and half to `compiler-next`) so a pie chart or bar chart adds
up to 100%. That shortcut violates `shared-legible-truth`: it invents a number
(`1.21 GiB`) that answers neither "how large is this workspace?" nor "how much
becomes eligible if I remove it?".

Following Terry Tao's observation that rigorous expertise should shape
approachable intuition rather than dumb it down, Loom keeps the exact
underlying set theory intact and presents it directly: disjoint chunk-set
partitions whose rows sum honestly to the store total, and union evaluation
over user-selected root sets so the jump from `300 MiB` and `700 MiB` to
`3.40 GiB` is immediately visible to a newcomer and verifiable by a systems
engineer.

## Guide-Level Explanation

### The Five-Quantity Accounting Vocabulary

Every disk-accounting view in Loom (terminal, `--json`, and browser explorer)
uses the same five quantities with fixed names:

1. **Files if checked out** (`logical_bytes`): Total size of the ordinary files
   that `loom checkout` would write, counting repeated files or chunks each
   time they appear in the directory tree.
2. **Distinct stored chunks** (`distinct_chunk_bytes`): Deduplicated sum of
   chunk payload bytes referenced by this workspace, artifact, or pin inside
   the store. Because identical files or shared chunks inside a single project
   are stored once, this is always less than or equal to *files if checked
   out*.
3. **Three-way disjoint breakdown of distinct stored chunks**: Every distinct
   chunk referenced by a protected root falls into **exactly one** bucket,
   assigned by strongest other holder:
   - **Shared with other protected roots:** Also referenced by at least one
     other Tier 1 pin, active sync journal, or Tier 2 live/unreadable
     `loom.lock`. Dropping this root leaves these chunks protected.
   - **Shared only with cache:** Referenced by no other Tier 1 or Tier 2 root,
     but still referenced by at least one Tier 3 cache snapshot. Dropping this
     root demotes these chunks from protected storage into the budget-evictable
     Tier 3 pool.
   - **Only used here:** Referenced by no other root in any tier. Dropping this
     root makes these chunks immediately eligible for deletion by `loom gc`.
   These three numbers always sum to *distinct stored chunks* with zero overlap
   and zero fractional splitting.
4. **Newly eligible on union drop (`newly_eligible(S)`):** Given a set `S` of
   one or more roots selected for hypothetical removal, the exact chunks whose
   *only* remaining holders lie inside `S`. Evaluating a union instead of
   summing individual "only used here" columns shows why dropping
   `compiler-main` (`300 MiB`) and `compiler-next` (`700 MiB`) together makes
   `3.40 GiB` newly eligible.
5. **OS block allocation and CoW checkout caveat:** Loom accounts for exact
   stored chunk payload bytes (`map_chunks.length`). Deleting a chunk blob from
   `~/.loom/store/v1/chunks/` removes the store's copy, which does **not**
   guarantee immediate OS free space if an independent CoW-cloned checkout on
   APFS, XFS, Btrfs, or ReFS still holds references to those physical extents,
   nor does payload accounting include filesystem block rounding, inode
   overhead, or SQLite WAL files.

### Workspace-First Default: `loom status`

When run inside `~/src/compiler-main`, `loom status` orients on that workspace
first instead of dumping every snapshot on the machine:

```console
$ cd ~/src/compiler-main
$ loom status
Workspace: ~/src/compiler-main
  Manifest: loom.toml  |  Lockfile: loom.lock (Tier 2 live, registered)

Artifacts (3 declared):
  sdk-2.4         synced             3.88 GiB files   3.82 GiB distinct   last recorded checkout: 4d ago
  bench-fixtures  lockfile drifted   790.00 MiB files 480.00 MiB distinct (loom.toml changed; run `loom lock`)
  wasm-sysroot    unlocked           -                -                   (missing from loom.lock; run `loom lock`)

Workspace Storage (currently locked snapshots in local store):
  Files if checked out:              4.65 GiB
  Distinct stored chunks:            4.29 GiB
    Shared with other protected:     3.82 GiB  (2 other protected roots; run `loom status --all` to list)
    Shared only with cache:        180.00 MiB  (demotes to Tier 3 if workspace is dropped)
    Only used here:                300.00 MiB  (immediately eligible for `loom gc` if dropped)

Store Summary (~/.loom/store/v1):
  Catalog-indexed chunks: 5.82 GiB  |  Pins: 1.62 GiB  |  Workspaces (excl. pins): 3.58 GiB  |  Cache: 640.00 MiB / 20.00 GiB budget
  Attention: 1 unreadable lockfile retained safely; run `loom status --all` for details.
  Note: Chunk bytes measure stored payloads, not OS blocks; CoW checkouts may still hold extents after `loom gc`.
```

Notice what happens immediately:

- The developer sees manifest-vs-lockfile-vs-store drift (`synced`,
  `lockfile drifted`, `unlocked`) on the first screen.
- The workspace's `4.65 GiB` checkout size is cleanly separated from its
  `4.29 GiB` of distinct stored chunks, which in turn partition cleanly into
  `3.82 GiB + 180.00 MiB + 300.00 MiB = 4.29 GiB`.
- Because `loom status` reads `catalog.sqlite` rather than walking every file
  in `chunks/`, default workspace inspection stays fast even on stores with
  tens of thousands of chunks.
- Human output and `--json` share the exact same visibility boundary (RFC 0005):
  without `--all`, neither surface enumerates unrelated project paths or pin
  names. When run outside any project directory (no enclosing `loom.toml` or
  `loom.lock`), both human and `--json` return the concise `store_summary`
  (aggregate tier totals, attention counts, and a hint to run `loom status
  --all`).

### Global Drill-Down: `loom status --all` and the Incidence Matrix

Running `loom status --all` shows the full store inventory and the disjoint
chunk-set incidence matrix:

```console
$ loom status --all
Loom Store: ~/.loom/store/v1
  Catalog-indexed chunks: 5.82 GiB (disjoint by strongest tier)
    Tier 1 (explicit pins & journals):          1.62 GiB
    Tier 2 (live workspaces, excl. Tier 1):     3.58 GiB
    Tier 3 (evictable cache, excl. Tier 1-2): 640.00 MiB  (budget: 20.00 GiB)

Attention:
  [unreadable lockfile] /mnt/archive/legacy-app/loom.lock (permission denied)
    Retained safely in Tier 2 until Loom can read it.

Tier 1 - Explicit Pins (never auto-evicted):
  release-2.3-sdk   snap_01J9X3T0...  distinct: 1.62 GiB  only here: 220.00 MiB  pinned: 34d ago  last recorded checkout: 31d ago
    reason: "offline bisect for customer ticket #4812"

Tier 2 - Project Workspaces (loom.lock roots):
  [live]       ~/src/compiler-main/loom.lock (2 locked)  distinct: 4.29 GiB  shared prot: 3.82 GiB  cache-only: 180.00 MiB  only here: 300.00 MiB  last recorded checkout: 4d ago
  [live]       ~/src/compiler-next/loom.lock (2 locked)  distinct: 4.51 GiB  shared prot: 3.82 GiB  cache-only:      0 B    only here: 700.00 MiB  last recorded checkout: 12d ago
  [unreadable] /mnt/archive/legacy-app/loom.lock (1 locked)  distinct: 0 B (metadata retained; see Attention)

Tier 3 - Evictable Cache (2 entries, 820.00 MiB total distinct; 640.00 MiB unshared with Tier 1-2):
  Band A (remote recipes): 1 snapshot   only here: 420.00 MiB   shared with protected: 180.00 MiB   last recorded checkout: 19d ago
  Band B (unnamed local):  1 snapshot   only here: 220.00 MiB   shared with protected:      0 B    last recorded checkout: never recorded

Shared Chunk Sets (disjoint - every chunk appears in exactly one row):
  compiler-main  compiler-next  pin:release-2.3  cache      CHUNK PAYLOAD
  ●              ●              ●                ·               1.40 GiB
  ●              ●              ·                ·               2.42 GiB
  ●              ·              ·                ●             180.00 MiB
  ●              ·              ·                ·             300.00 MiB
  ·              ●              ·                ·             700.00 MiB
  ·              ·              ●                ·             220.00 MiB
  ·              ·              ·                ●             640.00 MiB
  -----------------------------------------------------------------------
  Total catalog-indexed stored chunks                            5.82 GiB

Tip: Preview removing roots without modifying anything:
  `loom unpin release-2.3-sdk --dry-run`
  `loom gc --dry-run`
  `loom gc --dry-run --what-if-drop ~/src/compiler-main/loom.lock --what-if-drop ~/src/compiler-next/loom.lock`
  `loom gc --interactive`
```

Look at how readable the incidence matrix is:

- Every chunk in the store appears in **exactly one** row. The right column
  sums directly to `5.82 GiB` (`1,434 + 2,482 + 180 + 300 + 700 + 220 + 640 =
  5,956 MiB`).
- Reading the rows with `●` under `compiler-main` and `compiler-next` shows the
  exact reason neither workspace looks large in its `only here` column: the
  `2.42 GiB` row has `●` in both columns and nowhere else, and the `1.40 GiB`
  row also has `●` under `pin:release-2.3`.
- When a machine has 15 or more workspaces and pins, the matrix caps displayed
  columns cleanly (defaulting to 6 columns: the current workspace first if
  present, top overlapping or largest protected roots next, an `other protected
  (k)` rollup column, and a single `cache` rollup column). Because rollups are
  set unions of the remaining roots, the rows stay mutually disjoint and the
  right column still sums to the exact store total.

### Non-Destructive "What-If" Cleanup Previews

#### Single-pin dry run: `loom unpin --dry-run`

Before removing a Tier 1 pin, the user can ask what unpinning it changes:

```console
$ loom unpin release-2.3-sdk --dry-run
Dry run: removing Tier 1 pin `release-2.3-sdk` (snap_01J9X3T0...)
  Reason: "offline bisect for customer ticket #4812"
  Other active pins on this snapshot: none

Chunk impact if unpinned (distinct stored chunks: 1.62 GiB):
  Newly unreachable (eligible for `loom gc`):   220.00 MiB
  Newly demoted to Tier 3 cache:                   0 B
  Still protected by other roots:                 1.40 GiB  (compiler-main, compiler-next)

No pins or files were modified. Run without `--dry-run` followed by `loom gc` to remove chunks.
Note: Deleting chunk blobs does not guarantee immediate OS free space if CoW checkouts still hold those extents.
```

#### Policy-driven cleanup preview: `loom gc --dry-run`

`loom gc --dry-run` reports exact root pruning, conservative retention, blocked
journals, and Band A / Band B eviction candidates from the same
`RetentionAnalysis` snapshot:

```console
$ loom gc --dry-run --prune-cache
Dry run: GC preview for ~/.loom/store/v1 (budget: 0 B via --prune-cache)
  Protected roots: 1 Tier 1 pin, 2 live lockfiles, 1 unreadable lockfile (retained safely)
  Stale lockfile rows to prune: 0
  Tier 3 snapshots to evict: 1 Band A (remote), 1 Band B (unnamed local)

Chunk impact:
  Newly eligible chunk blobs to remove: 640.00 MiB (1,412 chunks)
  Unreferenced loose blobs on disk:         0 B (0 chunks)
  Still protected:                       5.19 GiB (including 180.00 MiB shared by compiler-main)

No catalog rows, lockfiles, or chunks were modified.
Note: Deleting chunk blobs does not guarantee immediate OS free space if CoW checkouts still hold those extents.
```

If an unreadable sync journal exists in `journal/`, `loom gc --dry-run` reports
the damaged journal path and states plainly that real `loom gc` will refuse to
delete chunks until `loom recover` resolves it.

#### Multi-root what-if previews: `loom gc --dry-run --what-if-drop` and `loom gc --interactive`

When a user or coding agent wants to evaluate combinations of roots ("what if I
retire both `compiler-main` and `compiler-next`, and also prune cache?"), both
non-interactive and interactive entry points live on `loom gc` (keeping `loom
status` purely descriptive):

- **Non-interactive (human + `--json`):**
  `loom gc --dry-run --what-if-drop <root>... [--prune-cache]` evaluates
  `newly_eligible(S)` over the named pins (`pin:<name>` or `snap_<ULID>`) and
  workspace lockfile paths and emits the exact `CleanupPreview` breakdown
  without modifying anything.
- **Interactive terminal selector:**
  `loom gc --interactive` (short `-i`) opens a strictly read-only terminal
  selector over the same `RetentionAnalysis` snapshot:

```text
What-if cleanup preview (read-only - nothing is deleted or modified)
Space: toggle root   c: toggle prune-cache   Enter: print commands   q: quit

  [x] workspace  ~/src/compiler-main/loom.lock    only here: 300.00 MiB
  [x] workspace  ~/src/compiler-next/loom.lock    only here: 700.00 MiB
  [ ] pin        release-2.3-sdk                  only here: 220.00 MiB  "offline bisect for customer ticket #4812"
  [ ] cache      Tier 3 evictable cache (2 snaps) only here: 640.00 MiB

Selected union (2 roots: compiler-main + compiler-next):
  Newly unreachable (eligible for `loom gc`):    3.40 GiB  (300 MiB + 700 MiB + 2.42 GiB shared only by selected)
  Newly demoted to Tier 3 cache:               180.00 MiB  (would also become eligible with `--prune-cache`)
  Still protected outside selection:             1.40 GiB  (held by pin:release-2.3-sdk)
```

Pressing `Enter` exits the selector without mutating anything and prints the
exact, auditable steps needed to realize that selection:

```text
To realize this selection (no changes were made):
  1. Remove or update these workspace lockfiles (Loom does not delete your project files):
       ~/src/compiler-main/loom.lock
       ~/src/compiler-next/loom.lock
  2. Run `loom gc` to prune stale lockfile rows and delete newly unreachable chunks (3.40 GiB).
     (Add `--prune-cache` to also remove 820.00 MiB of Tier 3 cache, including the 180.00 MiB demoted above.)
```

The interactive preview never edits a repository's `loom.lock`, never unlinks
user checkouts, and never deletes store blobs silently. The exact same
`RetentionAnalysis` engine powers Study 1 in the browser explorer (`loom
explore`), so terminal and browser users manipulate the same set math and see
identical numbers.

## Reference-Level Explanation

### 1. Formal Set-Theoretic Model

Let a consistent read-only store snapshot define:

- **Catalog-indexed chunks** $C_{\text{cat}}$: the set of distinct
  `ChunkDigest` values referenced by at least one row in `snapshot_maps JOIN
  map_chunks`. Every $c \in C_{\text{cat}}$ has an exact payload length
  $\text{len}(c) > 0$ from `map_chunks.length` (`u64`).
- **On-disk loose blobs** $C_{\text{disk}}$ (optional scan): the set of chunk
  digests present under `chunks/xx/<64-hex>`. The difference
  $C_{\text{orphan}} = C_{\text{disk}} \setminus C_{\text{cat}}$ is tracked
  separately as *unreferenced loose blobs on disk* and is never folded into
  root attribution.
- **Retention roots** $R = R_1 \cup R_2 \cup R_3$, where:
  - $R_1$ (**Tier 1 protected roots**):
    - Each row in `pins` (`state IN ('active', 'reserved')`), identified by
      `RootId::Pin(pin_id)`. Multiple pins pointing to the same `snapshot_id`
      are distinct roots in $R_1$ so that removing one pin still shows the
      other pin as protecting the snapshot.
    - Each readable `.loom-journal` file in `journal/` whose `snapshot_id` has
      no `pins` row, identified by `RootId::Journal(op_uuid)`. (If a journal's
      snapshot already has a `'reserved'` pin, the journal metadata attaches to
      that pin root rather than double-counting a holder.)
  - $R_2$ (**Tier 2 protected roots**):
    - Each canonical `lockfile_path` in `lockfile_roots` that has at least one
      retained row (either verified `Live` on disk, or retained conservatively
      because the lockfile is `Unreadable` due to I/O error, corrupt TOML, or
      unsupported schema version), identified by
      `RootId::Workspace(lockfile_path)`.
    - A workspace's chunk set $C(w)$ is the union of `snapshot_chunk_sizes`
      across all retained (`Live` or `Unreadable`) `lockfile_roots` rows for
      that path. Stale rows for that path are excluded from $C(w)$ and counted
      separately in `WorkspaceRoot.stale_artifact_count`.
  - $R_{\text{prot}} = R_1 \cup R_2$ (**all protected roots**).
  - $R_3$ (**Tier 3 evictable cache roots**):
    - Each `snapshot_id` in `snapshots` not referenced by any root in
      $R_{\text{prot}}$, identified by `RootId::Cache(snapshot_id)`, tagged
      with `CacheBand::A` (`origin == "remote_recipe"`) or `CacheBand::B`
      (`origin IN ("local_ingest", "local_sync")`).

For any root $r \in R$, let $C(r) \subseteq C_{\text{cat}}$ be its set of
distinct referenced chunks. For any chunk $c \in C_{\text{cat}}$, define:

$$H_{\text{prot}}(c) = \{ r \in R_{\text{prot}} \mid c \in C(r) \}, \qquad
  H_{\text{cache}}(c) = \{ r \in R_3 \mid c \in C(r) \}, \qquad
  H(c) = H_{\text{prot}}(c) \cup H_{\text{cache}}(c)$$

#### Exact Five-Quantity Definitions

For any protected root $r \in R_{\text{prot}}$:

1. **Files if checked out (`logical_bytes`):**
   - For a pin or journal root referencing snapshot $s$: `snapshots.logical_bytes`
     for $s$.
   - For a workspace root $w$: $\sum_{a \in \text{retained}(w)} \text{logical\_bytes}(a)$.
     (If two artifacts in the same `loom.lock` point to the same tree digest,
     each artifact contributes its logical checkout size because checking out
     both materializes both trees.)
2. **Distinct stored chunks (`distinct_chunk_bytes`):**
   $$\text{distinct}(r) = \sum_{c \in C(r)} \text{len}(c)$$
3. **Strict disjoint three-way partition** (precedence: other Tier 1/2
   protected $>$ cache only $>$ exclusive):
   - $C_{\text{prot-other}}(r) = \{ c \in C(r) \mid (H_{\text{prot}}(c) \setminus \{r\}) \neq \emptyset \}$
   - $C_{\text{cache-only}}(r) = \{ c \in C(r) \mid (H_{\text{prot}}(c) \setminus \{r\}) = \emptyset \;\land\; H_{\text{cache}}(c) \neq \emptyset \}$
   - $C_{\text{only}}(r) = \{ c \in C(r) \mid (H_{\text{prot}}(c) \setminus \{r\}) = \emptyset \;\land\; H_{\text{cache}}(c) = \emptyset \}$

   By construction, $\{C_{\text{prot-other}}(r), C_{\text{cache-only}}(r),
   C_{\text{only}}(r)\}$ is a partition of $C(r)$:
   $$\sum_{c \in C_{\text{prot-other}}(r)} \text{len}(c)
     + \sum_{c \in C_{\text{cache-only}}(r)} \text{len}(c)
     + \sum_{c \in C_{\text{only}}(r)} \text{len}(c)
     = \text{distinct}(r)$$

For a Tier 3 cache root $e \in R_3$, the same precedence partitions $C(e)$:
- *shared with protected roots*: $\{ c \in C(e) \mid H_{\text{prot}}(c) \neq \emptyset \}$,
- *shared only with other cache*: $\{ c \in C(e) \mid H_{\text{prot}}(c) = \emptyset \;\land\; (H_{\text{cache}}(c) \setminus \{e\}) \neq \emptyset \}$,
- *only used here*: $\{ c \in C(e) \mid H_{\text{prot}}(c) = \emptyset \;\land\; (H_{\text{cache}}(c) \setminus \{e\}) = \emptyset \}$.

For any subset of roots $S \subseteq R$ selected for hypothetical removal:

4. **Newly eligible on union drop (`newly_eligible(S)`):**
   - **Newly unreachable (immediately eligible for `loom gc` chunk deletion):**
     $$E_{\text{immediate}}(S) = \{ c \in C_{\text{cat}} \mid H(c) \neq \emptyset \;\land\; H(c) \subseteq S \}$$
   - **Newly demoted to Tier 3 cache** (loses all Tier 1/2 protection while at
     least one unselected Tier 3 root still holds it):
     $$E_{\text{demoted}}(S) = \{ c \in C_{\text{cat}} \mid H_{\text{prot}}(c) \neq \emptyset \;\land\; H_{\text{prot}}(c) \subseteq S \;\land\; (H_{\text{cache}}(c) \setminus S) \neq \emptyset \}$$
   - **Remaining protected chunks within $\bigcup_{r \in S} C(r)$:**
     $$E_{\text{still-prot}}(S) = \{ c \in \bigcup_{r \in S} C(r) \mid (H_{\text{prot}}(c) \setminus S) \neq \emptyset \}$$

   Notice two exact sanity invariants:
   - Monotonicity and superadditivity: for disjoint root sets $S_1, S_2$,
     $E_{\text{immediate}}(S_1 \cup S_2) \supseteq E_{\text{immediate}}(S_1) \cup E_{\text{immediate}}(S_2)$,
     with strict inclusion whenever chunks are held exclusively by roots split
     across $S_1$ and $S_2$.
   - Exact partition of selected chunks: for any selection $S \subseteq R_{\text{prot}}$
     (without Tier 3 entries in $S$), $E_{\text{immediate}}(S)$,
     $E_{\text{demoted}}(S)$, and $E_{\text{still-prot}}(S)$ form a disjoint
     partition of $\bigcup_{r \in S} C(r)$.
   - When `prune_cache = true`, all $R_3$ roots are added to $S$, moving
     $E_{\text{demoted}}(S)$ into $E_{\text{immediate}}(S \cup R_3)$.

5. **Store-wide tier summary bar:**
   The store-wide summary partitions $C_{\text{cat}}$ by strongest tier
   precedence ($T_1 > T_2 > T_3$):
   - $B_1 = \sum_{c \in C(R_1)} \text{len}(c)$
   - $B_2 = \sum_{c \in C(R_2) \setminus C(R_1)} \text{len}(c)$
   - $B_3 = \sum_{c \in C(R_3) \setminus (C(R_1) \cup C(R_2))} \text{len}(c)$
   - $B_1 + B_2 + B_3 = \sum_{c \in C_{\text{cat}}} \text{len}(c)$.

   Human output labels $B_2$ explicitly as `Workspaces (excl. pins)` and $B_3$
   as `Cache (excl. pins & workspaces)` (or `Tier 2 (live workspaces, excl.
   Tier 1)`) so readers never misread $B_2$ as the full size of all workspaces.

### 2. Shared Rust Core: `RetentionAnalysis`

Both `loom status`, `loom gc --dry-run`, `loom unpin --dry-run`, the
interactive terminal selector, RFC 0005's `--json` reports, and the browser
explorer (Study 1) consume one strictly read-only analysis core (placed in a
dedicated `src/accounting.rs` module re-exported through `src/retention.rs`, or
directly inside `src/retention.rs`):

```rust
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RootId {
    Pin { pin_id: i64 },
    Journal { op_uuid: String },
    Workspace { lockfile_path: PathBuf },
    Cache { snapshot_id: SnapshotId },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ChunkPartition {
    pub logical_bytes: u64,
    pub distinct_chunk_bytes: u64,
    pub shared_with_protected_bytes: u64,
    pub shared_with_cache_only_bytes: u64,
    pub exclusive_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageFreshness {
    /// Advisory `usage.last_used_at` timestamp (Unix seconds).
    Recorded { last_used_at: i64 },
    /// No access timestamp has been recorded in `usage`.
    NeverRecorded,
}

#[derive(Debug, Clone, Serialize)]
pub struct CleanupPreview {
    pub selected_roots: Vec<RootId>,
    pub prune_cache: bool,
    pub newly_unreachable_bytes: u64,
    pub newly_unreachable_chunks: usize,
    pub newly_demoted_to_cache_bytes: u64,
    pub still_protected_bytes: u64,
    pub blocking_protected_roots: Vec<RootId>,
    pub blocked_by_unreadable_journals: Vec<UnreadableJournalEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct IncidenceColumn {
    pub id: String,
    pub label: String,
    pub kind: IncidenceColumnKind, // Workspace, Pin, OtherProtected { count }, Cache { count }
}

#[derive(Debug, Clone, Serialize)]
pub struct IncidenceRow {
    /// Bitset / boolean mask aligned with `IncidenceMatrix::columns`.
    pub holders: Vec<bool>,
    pub chunk_count: usize,
    pub chunk_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct IncidenceMatrix {
    pub columns: Vec<IncidenceColumn>,
    pub rows: Vec<IncidenceRow>,
    pub total_chunk_bytes: u64,
}
```

#### Construction and Read-Only Guarantees (Seam with RFC 0005)

`RetentionAnalysis::load(paths: &StorePaths, opts: AnalysisOptions) -> Result<RetentionAnalysis>`:

- Acquires a shared lock **only** if `paths.lock_path` already exists
  (`paths.try_acquire_shared_existing()?`) and opens the catalog with
  `Catalog::open_readonly_consistent(&paths.catalog_path)?`. It never creates
  directories, lock files, SQLite files, or WAL files (`inspection-preserves-state`).
- If the store does not exist on disk (`store_initialized = false`), returns an
  empty `RetentionAnalysis` with the resolved `cache_budget_bytes` from
  `LoomConfig::load_for_store(&paths.root)`.
- By default (`opts.scan_unreferenced_blobs = false`), reads chunk sizes
  exclusively from `catalog.sqlite` (`snapshot_maps JOIN map_chunks`) in a
  single sequential SQL query rather than calling `blob_store.list_all()` and
  `fs::metadata` on every file under `chunks/`. This directly addresses RFC
  0005's query-bound requirement on stores with hundreds of snapshots.
- When `opts.scan_unreferenced_blobs = true` (used by `loom gc --dry-run` and
  `loom status --all --scan-blobs`), scans `chunks/` and computes
  `unreferenced_blob_count` and `unreferenced_blob_bytes` for
  $C_{\text{disk}} \setminus C_{\text{cat}}$.
- Builds dense integer root indices (`u32`) and chunk tables in memory so
  subsequent calls to:
  - `analysis.partition_for(&root_id) -> ChunkPartition`
  - `analysis.preview_drop(&selected, prune_cache) -> CleanupPreview`
  - `analysis.incidence_matrix(focus: Option<&RootId>, max_columns: usize) -> IncidenceMatrix`
  - `analysis.simulate_gc(&gc_opts) -> GcPreview`
  execute in memory with zero additional SQLite queries or filesystem I/O.
- Routes all non-fatal observations (`UnreadableLockfile`, `CorruptLockfile`,
  `UnreadableJournal`) through `LoomWarning` and embeds them in the report
  struct so RFC 0005's `--json` envelope captures warnings cleanly without
  interleaving unstructured stderr text.
- Unifies `run_three_tier_gc_locked` and `simulate_gc`: both consume the exact
  same Tier 1 root collection, Tier 2 lockfile verification, and Band A / Band
  B fractional-GDSF victim-selection helper so `loom gc --dry-run` can never
  disagree with `loom gc`.

### 3. Workspace Discovery and Three-Way Drift Reporting

When `loom status` runs without `--all`:

1. **Workspace resolution:**
   - If `--manifest <path>` is passed, load that manifest (failing with a
     structured error if it does not exist or is invalid).
   - Otherwise, walk upward from the current working directory to the nearest
     enclosing `loom.toml` or `loom.lock`, **stopping at a `.git` boundary**
     (a directory containing `.git`, file or directory, is checked and parent
     traversal stops there). This shared helper replaces CWD-only lookup in
     `LoomManifest::resolve_manifest_path` so `status`, `lock`, `fetch`, and
     `checkout` resolve workspaces identically from subdirectories.
   - If neither `loom.toml` nor `loom.lock` exists within the search boundary,
     both human output and `--json` (RFC 0005) return `scope: "store_summary"`
     with aggregate tier totals, attention counts, and a hint to pass `--all`,
     omitting unrelated local workspace paths and pin names (strict human /
     `--json` parity).

2. **Per-artifact three-way drift classification:**
   For the union of artifact names across `loom.toml` (if present) and
   `loom.lock` (if present), classify each artifact into an explicit state:

   | State | `loom.toml` | `loom.lock` | Local Store (`catalog.sqlite` & `lockfile_roots`) | Recommended Next Step |
   | --- | --- | --- | --- | --- |
   | `synced` | Present (`rd`) | Matches `rd`, pins `td` | Complete snapshot for `td` cached and registered in `lockfile_roots` | None |
   | `unregistered` | Present (`rd`) | Matches `rd`, pins `td` | Complete snapshot cached, but `lockfile_roots` has no row for this path | `loom fetch` (registers Tier 2 protection) |
   | `not_cached` | Present (`rd`) | Matches `rd`, pins `td` | No complete snapshot for `td` in store | `loom fetch` |
   | `lockfile_drifted` | Present (`rd_m`) | Present (`rd_l != rd_m`) | Any (locked snapshot may still be cached) | `loom lock` |
   | `unlocked` | Present | Absent | N/A | `loom lock` |
   | `stale_in_lockfile` | Absent | Present | Locked snapshot may still be registered in `lockfile_roots` | `loom lock` (prunes stale entry; `--frozen` refuses it) |
   | `lockfile_only` | Absent (`loom.toml` missing) | Present | Cached or not cached | Restore `loom.toml` or treat lockfile as standalone |

   Note on cache completeness check: to keep default `loom status` strictly
   bounded without statting every chunk on disk, `synced` verifies that
   `catalog.sqlite` has a snapshot row matching `tree_digest` whose
   `snapshot_maps` and `map_chunks` rows exist (catalog-indexed presence). Full
   on-disk BLAKE3 chunk verification remains the job of `loom verify`. If the
   workspace's `loom.lock` exists on disk while `loom.toml` is malformed, or
   vice versa, `loom status` reports the exact parse error for that file
   without crashing the store summary.

3. **Workspace-scoped privacy boundary:**
   In default `loom status` (both human output and `--json`, without `--all`),
   `shared_with_protected_bytes` and `other_protected_holder_count` are
   reported accurately without naming unrelated workspace filesystem paths or
   pin names outside the current project. Passing `--all` opts into the full
   root list and incidence matrix.

### 4. Disjoint Chunk-Set Incidence Matrix and Column Capping

Given an ordered list of display columns $K = [k_1, k_2, \dots, k_m]$ where
each column represents a disjoint subset of roots $G(k_i) \subseteq R$ whose
union covers all roots ($\bigcup_{i=1}^m G(k_i) = R$):

1. **Column selection (deterministic, capped at `max_columns`, default `6`):**
   - Reserve up to 1 column at the right for `cache` (all $R_3$ snapshots, if
     $R_3$ is non-empty).
   - If invoked with a focused workspace $w$, place $w$ as column 1.
   - Let remaining protected roots be $R_{\text{rem}} = R_{\text{prot}} \setminus \{w\}$.
   - If $|R_{\text{rem}}|$ fits within the remaining column budget, display
     each root as its own column, ordered by:
     - overlap bytes $|C(w) \cap C(r)|$ descending (when focused on $w$),
     - then `distinct(r)` descending,
     - then canonical root label ascending (deterministic tie-breaker).
   - Otherwise, reserve 1 column for `other protected (k)` (where $k$ is the
     count of collapsed roots), pick the top protected roots filling the
     remaining slots by the same sort key, and group the rest into `other
     protected (k)`.
   - CLI flag `--max-columns <N>` allows widening or narrowing the table
     (respecting terminal width unless `--no-truncate` is passed); `--json`
     exports the full uncollapsed holder bitsets alongside the capped display
     matrix when `--all` is requested.

2. **Row construction:**
   - For every chunk $c \in C_{\text{cat}}$, compute its column bitmask
     $b(c) \in \{0, 1\}^m$ where bit $i$ is `1` iff $H(c) \cap G(k_i) \neq \emptyset$.
   - Group chunks by identical bitmask $b(c)$ and sum $\text{len}(c)$ per group.
   - Sort rows deterministically by:
     1. Popcount (number of `●` columns) descending, so the broadest shared
        cores appear at the top and exclusive per-root remainders appear at the
        bottom (or by `chunk_bytes` descending within the same popcount, then
        bitmask lexicographically).
   - **Exactness invariant:** Because every chunk $c \in C_{\text{cat}}$ maps
     to exactly one bitmask $b(c)$, the sum of `chunk_bytes` across all rows
     always equals $\sum_{c \in C_{\text{cat}}} \text{len}(c)$ regardless of
     column capping.

### 5. Truthful Retention Context

#### Unreadable Lockfiles, Partial Staleness, and Disconnected Volumes

`verify_lockfile_roots_on_disk` in `src/retention.rs` classifies each
registered `lockfile_path` into one of four observable states (extending
`WorkspaceLockState`):

- `Live`: lockfile exists, parses as `schema = 1`, and at least one registered
  artifact still matches its locked `tree_digest`. If other rows for the same
  path no longer match `loom.lock`, `WorkspaceRoot.stale_artifact_count > 0`
  is surfaced explicitly instead of being hidden.
- `Unreadable { reason }`: lockfile could not be read due to a non-`NotFound`
  I/O error (e.g., `PermissionDenied`, device error) or could not be parsed as
  a supported lockfile schema (`CorruptLockfile`). All registered rows for that
  path are retained conservatively in Tier 2 until Loom can inspect the file
  again, and the exact reason is shown in both the row and the `Attention`
  section.
- `Stale`: lockfile is confirmed absent on a mounted volume or none of its
  registered artifacts still match. Its rows are eligible for pruning on the
  next `loom gc`.

**Important edge case uncovered in current `src/retention.rs`:** Today,
`verify_lockfile_roots_on_disk` treats any `ErrorKind::NotFound` on
`fs::read_to_string(lockfile_path)` as `Stale`. On macOS and Linux, however,
reading `/Volumes/ArchiveSSD/repo/loom.lock` when `ArchiveSSD` is unmounted
also returns `ENOENT` (`NotFound`), which would cause `loom gc` to prune a
disconnected drive's lockfile roots! Stage 2 bundles nullable volume/mountpoint
metadata columns on `lockfile_roots` into the same `SCHEMA_USER_VERSION = 2`
migration as `pins.reason` (with a mount-prefix fallback for migrated v1 rows
where volume metadata is `NULL`) so an unmounted external drive classifies as
`Unreadable { reason: "volume not mounted" }` rather than `Stale`.

#### Damaged Sync Journals Blocking Cleanup

In `src/retention.rs`, `run_three_tier_gc_locked` returns an error immediately
if `read_journal_file` fails on any file in `journal/`, refusing to delete
chunks when an in-flight `loom sync` snapshot might be protected by that
journal. `RetentionAnalysis` preserves this exact safety rule:

- `loom status` and `loom status --all` display an `Attention` banner listing
  every unreadable journal path and its parse/checksum error, stating that
  `loom gc` will refuse to run until `loom recover` resolves the journal.
- `loom gc --dry-run` still computes the hypothetical cleanup preview for
  legibility, clearly marks `blocked_by_unreadable_journals` in both human text
  and `--json`, and exits with the policy/refusal code defined in RFC 0005
  (while real `loom gc` refuses to modify the catalog or delete any blobs).

#### Optional Pin Reasons (`loom pin --reason "..."`)

Users frequently return to a store weeks later unable to remember why a Tier 1
pin exists. This RFC adds an optional `--reason <TEXT>` flag to:

- `loom pin <ref> [--name <tag>] [--reason <text>]`
- `loom ingest <dir> --name <tag> [--reason <text>]`
- `loom sync <dir> --name <tag> [--reason <text>]`

Validation rules:
- `--reason` without `--name` on `ingest` or `sync` is rejected (unnamed
  snapshots are Tier 3 evictable, not pins). On `loom pin`, `--reason` is valid
  for both named and unnamed Tier 1 pins.
- Reasons are UTF-8 strings trimmed of leading/trailing whitespace, rejected if
  empty after trimming or longer than `512` bytes, and normalized for single-line
  terminal rendering (control characters escaped/rejected).

**Storage and backward-compatibility story (`catalog.sqlite` and `.meta`):**

Inspection of `src/catalog.rs` and `src/meta.rs` shows two concrete format
boundaries today:

1. `catalog.sqlite` is at `SCHEMA_USER_VERSION = 1`, and `pins` has columns
   `(pin_id, snapshot_id, name, state, op_uuid, pinned_at)`.
2. `snapshots/<id>.meta` uses `META_MAGIC = b"LMTA"` and
   `META_VERSION_V1 = 1` with positional binary encoding and a strict check
   rejecting both `ver != 1` and any trailing bytes (`cur.remaining() != 0`).

Therefore, pin reasons cannot be smuggled into `LMTA` v1 without breaking older
decoders. The proposed migration path is strictly additive and non-disruptive:

- **SQLite (`SCHEMA_USER_VERSION = 2`):** On writable open of a v1 catalog,
  execute `ALTER TABLE pins ADD COLUMN reason TEXT;` together with nullable
  volume/mountpoint metadata on `lockfile_roots` and bump `PRAGMA
  user_version = 2` inside a single transaction. On read-only open
  (`open_readonly_consistent`), Loom accepts both `user_version = 1` (treating
  `reason` and volume metadata as `NULL`) and `user_version = 2` without
  migrating or writing to disk (`inspection-preserves-state`).
- **`.meta` disaster recovery (`META_VERSION_V2 = 2`):** Extend `MetaPin` with
  `pub reason: Option<String>`. `SnapshotMetaExport::decode` supports both v1
  (decoding `reason: None`) and v2 (reading `reason: read_opt_str()?` after
  `pinned_at`). When encoding, Loom writes `META_VERSION_V1` if every pin in
  the export has `reason == None`, and `META_VERSION_V2` only when at least one
  pin carries a reason (working default). This keeps existing `.meta` files
  bit-for-bit readable by older Loom binaries whenever `--reason` is not used,
  while preserving pin reasons across `loom catalog rebuild` whenever
  `--reason` is used.

#### Last Recorded Checkout Age (No "Unused" Claims, No Auto-Expiry)

`catalog.sqlite` already maintains `usage(snapshot_id, last_used_at, use_count,
decayed_freq, acquisition_cost)`. Today, `upsert_usage_cost` writes
`last_used_at` on `lock` and `fetch`, and `record_advisory_usage` updates
`last_used_at` on cache-hit `fetch` and `checkout` with a 50 ms busy timeout
(silently skipped on `SQLITE_BUSY` or read-only catalogs).

This RFC surfaces `last_used_at` strictly as **`last recorded checkout`** (or
`never recorded` when no `usage` row exists for a snapshot, such as a local
ingest that has never been checked out):

- For a Tier 2 workspace with multiple artifacts, the workspace's timestamp is
  the maximum `last_used_at` across its locked snapshots (`never recorded` if
  none has a row).
- Loom **never** labels a workspace, pin, or snapshot as `"unused"` or
  `"inactive"`. A developer may compile against an existing checkout directory
  hundreds of times without running another `loom checkout`, and Loom does not
  run background watchers or crawl user directories.
- Age is purely informational: explicit Tier 1 pins never auto-expire, and live
  Tier 2 lockfile roots never auto-evict (`explicit-durability-boundaries`).

### 6. CLI Contract Summary

| Command | Behavior |
| --- | --- |
| `loom status [--manifest <path>]` (alias `cache`) | Workspace-first report when an enclosing `loom.toml` or `loom.lock` is found (walking up to `.git`), with three-way drift lines and five-quantity accounting; concise `store_summary` with `--all` hint outside a project (strict human / `--json` parity). Purely descriptive and strictly non-creating. |
| `loom status --all [--max-columns <N>] [--no-truncate] [--scan-blobs]` | Global drill-down across Tier 1, Tier 2, Tier 3, attention items, and the disjoint chunk-set incidence matrix. Strictly non-creating. |
| `loom gc --dry-run [--cache-budget <size>] [--prune-cache] [--what-if-drop <root>...]` | Previews stale lockfile pruning, retained unreadable lockfiles, blocked sync journals, Band A / Band B eviction candidates, and—when `--what-if-drop` is repeated—multi-root `newly_eligible(S)` union cleanup impact in both human and `--json` modes using `RetentionAnalysis`. |
| `loom gc --interactive` (or `-i`) | Opt-in read-only terminal "what-if" selector evaluating `newly_eligible(S)` over toggled roots and printing copyable commands on exit. Refuses to launch without a TTY and never deletes files. |
| `loom unpin <target> [--dry-run]` | Removes a pin (or previews removal with `--dry-run`), reporting newly unreachable bytes, newly demoted cache bytes, and remaining protected holders in human or `--json` mode. |
| `loom pin <ref> [--name <tag>] [--reason <text>]` | Stores optional pin reason in `pins.reason` and `snapshots/<id>.meta`. Same `--reason` option allowed on `ingest --name` and `sync --name`. |

`status`, `gc`, and `unpin` (both `--dry-run` and non-dry-run) inherit the
versioned `--json` envelope and exit codes from RFC 0005.

### 7. Honest OS Block and CoW Extent Caveat

Every human-readable accounting summary and `--json` report includes an
explicit distinction between **stored chunk payload bytes** (observed exactly
from `map_chunks.length` or loose blob `len()`) and **OS disk blocks freed**:

- Deleting a chunk blob from `chunks/` removes the store's directory entry and
  reference count. On CoW filesystems (APFS, XFS, Btrfs, ReFS), any independent
  checkout previously created via `try_clone_into` holds its own filesystem
  extent references; the OS reclaims physical blocks only after the last
  cloned file sharing those extents is deleted or overwritten.
- Conversely, small chunks (for example, 1 KiB blobs stored as loose files in
  `LooseBlobStore`) occupy at least one filesystem allocation block (typically
  4 KiB) on disk, so payload sums can understate allocated blocks for stores
  dominated by tiny files.
- Reports therefore never print "will free X GiB of disk space"; they report
  exact wording: **"eligible to remove X GiB of stored chunk payloads"** (or
  **"newly unreachable: X GiB"**), paired with a concise caveat note.

## Drawbacks

1. **Higher initial conceptual density for the incidence matrix.** A newcomer
   glancing at a dot-matrix (`● ● ·  2.42 GiB`) needs two seconds to read the
   column headers, whereas a flat table with one number per project looks
   instantly familiar—even though the flat table gives wrong answers whenever
   chunks are shared. Good default scoping (workspace-first `loom status`
   without the matrix, reserving the matrix for `--all`) limits exposure until
   the user asks for the global breakdown.
2. **In-memory chunk-holder graph size on huge stores.** Building
   `RetentionAnalysis` loads distinct `(root_index, chunk_digest, length)`
   edges from `catalog.sqlite`. For a store with `500,000` distinct chunks
   across `20` workspaces, integer-indexed bitsets or sorted vectors stay
   under ~`40 MiB` of RAM and compute in tens of milliseconds, which is
   comfortable on developer laptops, though extreme stores with millions of
   tiny chunks may eventually benefit from SQL-side pre-aggregation by exact
   holder signature.
3. **Interactive terminal UI dependency and maintenance.** Adding an opt-in
   terminal selector (`--interactive`) introduces keyboard/TTY handling (such
   as `crossterm` / `ratatui` or a minimal raw-mode loop) that must work
   cleanly across macOS, Linux, and Windows terminals and degrade gracefully
   when stdout is not a TTY.
4. **Catalog and `.meta` format bump for `--reason`.** Supporting durable pin
   reasons bumps `SCHEMA_USER_VERSION` from `1` to `2` and introduces
   `META_VERSION_V2`. Older Loom binaries cannot open a migrated v2 catalog
   (by design, per `check_schema_version_compatible` in `src/catalog.rs`),
   though selective v1 `.meta` encoding keeps untouched pins backward-readable
   at the `.meta` layer.

## Rationale and Alternatives

### Alternative 1: Fractional Attribution (Pie Charts / Proportional Split)

A common approach in storage dashboards (and already used *internally* by
Loom's Tier 3 GDSF eviction ranker in `src/retention.rs`) is to attribute each
shared chunk $c$ evenly across its $k = |H(c)|$ holders as $\text{len}(c) / k$.

- **Strongest case for it:** Every project gets a single "attributed size"
  column, and summing that column across all projects equals the store's total
  bytes. Visual pie charts and stacked bars are effortless to draw and need no
  new notation.
- **Why we reject it for human accounting:** Fractional attribution answers
  *neither* question a developer actually asks. For `compiler-main` and
  `compiler-next` sharing a `2.42 GiB` SDK, attributing `1.21 GiB` to each
  implies that deleting `compiler-main` frees `1.51 GiB` (false: it frees
  `300 MiB`) and implies that checking out `compiler-main` needs `1.51 GiB`
  (false: it needs `4.65 GiB` of files and `4.29 GiB` of chunks). Fractional
  cost stays strictly where it belongs: an internal tie-breaker inside Tier 3
  GDSF eviction (`src/retention.rs`), never a human-facing disk-usage metric.

### Alternative 2: Keep Today's Flat Table and Add Only `loom status --workspace`

We could keep the existing two-column `files` + `only here` global dump as the
default, add a `--workspace` flag for drift lines, and skip both the three-way
partition and the incidence matrix.

- **Strongest case for it:** Minimal code change, zero new visualization
  concepts, and no change to existing `loom status` output for users who run it
  from inside a project expecting the global list.
- **Why we reject it:** It leaves the two most confusing traps intact. First,
  `only here` still misreports chunks shared only with Tier 3 cache as `0 B`
  and still hides intra-workspace deduplication (`files` vs. `distinct stored
  chunks`). Second, when two worktrees share a `2.42 GiB` SDK, both rows show
  small `only here` numbers (`300 MiB` and `700 MiB`) while total store usage
  is `5.82 GiB`, leaving the developer with no way to discover where the
  missing `3.82 GiB` went or what dropping both worktrees unlocks.

### Alternative 3: Track Live Checkouts via `.loom-receipt` Files or a Background Watcher

To answer "is this checkout still in use?" and "are CoW extents still held on
disk?", Loom could record every checkout path in `catalog.sqlite`, drop a
hidden `.loom-receipt` marker in checked-out trees, or run a background daemon
scanning directories and filesystem extent maps (`FIEMAP` / APFS clone counts).

- **Strongest case for it:** It could estimate real OS block reclamation after
  deleting a chunk blob and tell users which working directories still exist on
  disk.
- **Why we reject it:** It breaks three project axioms at once. Tracking paths
  in checkouts pollutes independent working trees (`independence-over-aliasing`),
  background daemons violate Loom's daemonless baseline
  (`portability-and-reality-first`), and scanning user directories during
  inspection violates bounded, non-mutating reads (`inspection-preserves-state`).
  Even with checkout paths, a user moving or renaming a directory invalidates
  the tracking silently. Reporting advisory *last recorded checkout* age and
  stating the CoW extent caveat plainly is honest and sustainable across all
  three operating systems.

## Prior Art

- **UpSet plots (Lex et al., 2014):** UpSet replaces illegible multi-set Venn
  diagrams with a dot-matrix of exact set intersections paired with a bar chart
  of each disjoint intersection's cardinality. Loom's terminal incidence matrix
  is a direct typographic adaptation of UpSet for chunk-holder sets, giving
  exact disjoint rows that sum vertically.
- **`nix path-info -S` / `nix-store --query --size`:** Separates *narSize*
  (individual path size) from *closureSize* (full dependency closure) and
  uses `nix-store --gc --print-dead` for dry-run cleanup previews. Loom extends
  this idea to chunk-level deduplication across sibling artifacts and adds
  multi-root union evaluation (`newly_eligible(S)`).
- **`docker system df -v`:** Reports total size alongside a `RECLAIMABLE`
  column for images, containers, and build cache, demonstrating both the value
  of a concise summary table and the confusion caused when shared layers make
  per-image sizes appear larger than total disk usage without explaining
  overlap.
- **`git count-objects -vH` and `cargo clean --dry-run`:** Show the value of
  distinguishing logical/loose objects from indexed storage and of letting
  users inspect exact cleanup effects before deleting anything.

## Unresolved Questions

Design decisions settled for Stage 2 (`accepted`):

- **Multi-root cleanup preview entry points (Decision):** Anchored on `loom gc`
  — both non-interactive `loom gc --dry-run --what-if-drop <root>...` (human +
  `--json`) and the read-only `loom gc --interactive` (`-i`) terminal selector
  ship in Stage 2, keeping `loom status` purely descriptive.
- **Workspace discovery depth (Decision):** Walk upward from CWD to the nearest
  enclosing `loom.toml` / `loom.lock`, stopping at a `.git` boundary,
  consistently across `status`, `lock`, `fetch`, and `checkout`.
- **Working defaults held for Stage 2 dogfooding:**
  - Strict human/`--json` visibility parity without `--all` (no naming of
    unrelated repos or pins; concise `store_summary` outside a workspace).
  - Incidence matrix capped at `6` columns by default (`current workspace` if
    present, top protected roots by overlap/distinct bytes, `other protected
    (k)`, and `cache`).
  - Selective `META_VERSION_V1` / `META_VERSION_V2` `.meta` encoding (v1 when
    no pin reasons are present, v2 when any pin carries a reason).
  - Volume/mountpoint metadata bundled on `lockfile_roots` in the same
    `SCHEMA_USER_VERSION = 2` migration as `pins.reason` (with mount-prefix
    fallback for migrated v1 rows).

## Future Possibilities

- **Browser explorer integration (Study 1 / `loom explore`):** Serializing
  `RetentionAnalysis` directly into the static HTML export or loopback
  explorer gives the browser UI the exact same persistent tier bar, workspace
  list, and live union-drop evaluator without duplicating a single line of
  retention math.
- **Per-artifact drill-down within a workspace:** Extending `loom status
  --artifact <name>` (or integrating with future `loom inspect`) to show the
  five-quantity partition and overlap holders for a single locked artifact
  inside a large monorepo `loom.toml`.
- **Optional OS block probes in `loom doctor --probe`:** Keeping `loom status`
  strictly fast and catalog-based while letting an explicit diagnostic command
  report real allocated filesystem blocks (`st_blocks` / `GetCompressedFileSizeW`)
  and CoW clone readiness when a user specifically asks why OS disk usage
  differs from chunk payload bytes.


