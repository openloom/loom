---
stage: available
axioms:
  - ax:logical-identity-over-physical-layout
  - ax:independence-over-aliasing
  - ax:explicit-durability-boundaries
  - ax:portability-and-reality-first
requires:
  - 0001 >= accepted
  - 0002 >= accepted
  - 0003 >= accepted
---

# RFC 0004: Declarative Recipes, Archive Adapters, and Retention GC

## Summary

This RFC defines Loom's declarative artifact layer—a single project-level
`loom.toml` manifest with declared target `platforms` and a machine-generated
`loom.lock` lockfile stored outside `~/.loom/store`—together with a decoupled
byte-acquisition and archive-unpacking adapter pipeline (`HTTPS`, local files,
`raw`, `tar`+`gzip`/`zstd`, and `zip`), a three-tier durability and lockfile-liveness
retention model (`loom pin` / `loom unpin`, `loom.lock` liveness roots, and
cost/frequency-aware budget eviction under a built-in `20 GiB` default cap), and
disk-cost transparency (`loom status` / `loom cache` reporting both logical/referenced
and unique/reclaimable bytes). Together with unified `loom checkout`, these
mechanisms let users declaratively acquire remote or archived artifacts, wipe
and deterministically rebuild `~/.loom/store` to the exact same RFC 0001 `Tree`
digest, and keep local disk usage automatically bounded without ever silently
deleting explicit pins, active project lockfile dependencies, or the shared
chunks they depend on.

## Motivation

Loom's promise is simple: *describe an artifact once, materialize exactly the
files you need anywhere as ordinary independent files, and deduplicate bytes
across versions and projects.* RFC 0001 establishes how Loom identifies an
artifact (canonical per-directory Merkle `Tree` objects decoupled from physical
`ChunkMap`s), RFC 0002 defines the local chunk store and safe CoW-or-streaming
materialization, and RFC 0003 specifies crash-recoverable in-place `loom sync`.

What those three RFCs deliberately leave open are the two lifecycle edges that
make a content-addressed store practical over months of real work:

1. **Declarative acquisition, platform compatibility, and wipe-and-rebuild
   reproducibility.** Teams need to pin external toolchains, SDK tarballs,
   prebuilt binaries, and datasets in source control so every developer laptop
   and CI runner materializes the exact same tree—even after deleting
   `~/.loom/store` completely. Running `curl | tar` in a shell script loses
   deduplication across consecutive versions, invites archive-extraction
   vulnerabilities, hides cross-platform filename hazards until checkout fails
   on another OS, and has no canonical content identity.
2. **Bounded local disk usage without silent data loss or broken active repos.**
   A local chunk store without garbage collection grows monotonically until it
   fills the user's SSD. Yet a naive LRU cache over everything in
   `~/.loom/store` would fail in two opposite ways: evicting an explicitly
   pinned local snapshot or offline toolchain causes data loss or breaks offline
   work, while evicting an artifact still referenced by an active repository's
   `loom.lock` forces needless re-downloads the moment a developer switches
   branches or rebuilds. Conversely, leaving superseded lockfile versions and
   one-off unnamed snapshots around forever leaks tens of gigabytes.

Earlier Loom sketches attempted to solve garbage collection by tracking
checked-out working directories as "leases" backed by hidden `.loom-receipt`
files. That approach breaks down under everyday developer behavior: deleting a
working tree is often the exact moment you expect to restore it from the store,
moving a folder invalidates path-keyed leases silently, and hidden sentinel
files pollute ordinary workspaces.

The sound resolution is a **three-tier durability boundary**
(`ax:explicit-durability-boundaries`): explicit pins (including named local
snapshots) never auto-evict, artifacts referenced by existing project
`loom.lock` files stay live while referenced via lightweight catalog weak
pointers (with zero `.loom-receipt` files in output directories), and only
unreferenced caches and unnamed local snapshots compete under a default
evictable budget using cost/frequency-aware ranking. Keeping declarative recipes
and lockfiles outside the store preserves deterministic wipe-and-rebuild, while
keeping logical identity independent of local chunking
(`ax:logical-identity-over-physical-layout`) ensures lockfiles remain stable
across machines and future chunking profiles.

## Guide-Level Explanation

### End-to-End Walkthrough

Consider a developer maintaining a repository that depends on two consecutive
releases of a cross-platform compiler toolchain (`acme-cc` `1.4.0` and `1.4.1`,
distributed as `.tar.zst` archives over HTTPS) plus a Linux-only
cross-compilation sysroot (`linux-sysroot`, whose headers contain case-distinct
filenames such as `xt_CONNMARK.h` and `xt_connmark.h`). All three live in a
single project-level `loom.toml` checked into Git alongside the codebase:

```toml
# loom.toml
schema = 1

[artifacts.toolchain-1_4_0]
# `platforms` defaults to ["linux", "macos", "windows"] when omitted
source = { url = "https://releases.example.com/acme-cc/acme-cc-1.4.0-aarch64-darwin.tar.zst" }
transforms = [
  { op = "unzstd" },
  { op = "untar" },
  { op = "strip_prefix", prefix = "acme-cc-1.4.0" },
]

[artifacts.toolchain-1_4_1]
platforms = ["linux", "macos", "windows"]
source = { url = "https://releases.example.com/acme-cc/acme-cc-1.4.1-aarch64-darwin.tar.zst" }
transforms = [
  { op = "unzstd" },
  { op = "untar" },
  { op = "strip_prefix", prefix = "acme-cc-1.4.1" },
]

[artifacts.linux-sysroot]
platforms = ["linux"]
source = { url = "https://releases.example.com/sysroot/linux-gnu-2.39.tar.zst" }
transforms = [
  { op = "unzstd" },
  { op = "untar" },
  { op = "strip_prefix", prefix = "sysroot" },
]
```

First, the developer resolves and locks the recipes. Loom streams each archive
over HTTPS, enforces archive trust boundaries while chunking on the fly,
computes portability facts over every `Tree` entry (failing fast if an entry
violates any platform in `platforms`), commits canonical `Tree` and `ChunkMap`
objects into `~/.loom/store/v1/`, writes `loom.lock` next to `loom.toml`, and
registers a weak pointer to `./loom.lock` in `catalog.sqlite` (`lockfile_roots`)
so all locked trees stay live in Tier 2 while this project's `loom.lock`
references them:

```console
$ loom lock
Locking 3 artifacts from loom.toml...
  toolchain-1_4_0  downloaded 68.4 MiB -> 184.2 MiB logical (184.2 MiB new,   0.0 MiB reused)
                   tree: blake3:7c9e2a41...d018 | platforms: linux, macos, windows (ok)
  toolchain-1_4_1  downloaded 69.1 MiB -> 186.0 MiB logical ( 31.6 MiB new, 154.4 MiB reused [83.0%])
                   tree: blake3:4b10f8c3...9a72 | platforms: linux, macos, windows (ok)
  linux-sysroot    downloaded 24.0 MiB ->  72.5 MiB logical ( 72.5 MiB new,   0.0 MiB reused)
                   tree: blake3:91d4c08a...3e12 | platforms: linux (case_collisions: true)
Wrote loom.lock (schema v1). Registered ./loom.lock as Tier 2 liveness root.
```

Because `1.4.0` and `1.4.1` share most of their runtime libraries and headers,
FastCDC deduplicates 83% of the second release's bytes automatically. Meanwhile,
`linux-sysroot` ingests cleanly even on macOS or Windows because `~/.loom/store`
stores any valid UTF-8 POSIX tree (RFC 0001) and `platforms = ["linux"]`
explicitly scopes its authoring compatibility contract; a clean subtree such as
`linux-sysroot:/usr/bin` can even be checked out on macOS or Windows if that
subtree has no target-volume collisions (RFC 0002).

The developer materializes `toolchain-1_4_1`—or just its `bin/` subtree—using
the unified `loom checkout` command (writing ordinary independent files with
zero hidden `.loom-receipt` sentinels inside `./tools/acme-cc`):

```console
$ loom checkout toolchain-1_4_1 ./tools/acme-cc
Checked out toolchain-1_4_1 (blake3:4b10f8c3...9a72) -> ./tools/acme-cc
  412 files (186.0 MiB) | 389 single-chunk cloned (CoW), 23 multi-chunk streamed | 0.19s
```

Now prove that `~/.loom/store` is genuinely reconstructible for locked recipes.
Wipe the store completely and re-checkout from `loom.lock`:

```console
$ rm -rf ~/.loom/store
$ loom checkout toolchain-1_4_1 ./tools/acme-cc-rebuilt
Cache miss for toolchain-1_4_1; acquiring pinned source from ./loom.lock...
  verified source blake3:91af0c... (69.1 MiB)
  verified tree   blake3:4b10f8c3...9a72 (exact match)
Checked out toolchain-1_4_1 (blake3:4b10f8c3...9a72) -> ./tools/acme-cc-rebuilt
  412 files (186.0 MiB) | 389 single-chunk cloned (CoW), 23 multi-chunk streamed | 1.84s
```

The rebuilt tree digest is bit-for-bit identical to the digest pinned in
`loom.lock`, even if a future version of Loom changed its local FastCDC profile.
If the developer needs guaranteed offline availability for `toolchain-1_4_1`
even after switching branches or deleting the repo, they explicitly pin it into
Tier 1 (which writes an independent `snapshots/<id>.meta` recovery export):

```console
$ loom pin toolchain-1_4_1 --name acme-1.4.1-offline
Pinned snap_01J9X3T0... (name: acme-1.4.1-offline, Tier 1) -> tree blake3:4b10f8c3...9a72
```

Next, the developer pre-populates the rest of `./loom.lock` via `loom fetch`,
captures a named local snapshot (automatically a Tier 1 named pin) and an
unnamed scratch snapshot (Tier 3, budget-evictable), and then removes
`toolchain-1_4_0` from `loom.toml` and re-runs `loom lock` so `toolchain-1_4_0`
is no longer referenced by `./loom.lock`:

```console
$ loom fetch
Fetched 2 missing artifacts from ./loom.lock (toolchain-1_4_0, linux-sysroot).

$ loom ingest ./scratch-build --name exp-baseline
Committed Tier 1 named pin snap_01J9X4K8... (name: exp-baseline)
  tree: blake3:e52d9104...6f11 | 94.0 MiB logical (18.5 MiB new, 75.5 MiB reused)

$ loom ingest ./tmp-run
Committed unnamed snapshot snap_01J9X5M2... (Tier 3, budget-evictable)
  tree: blake3:a20f77b1...440c | 42.0 MiB logical (42.0 MiB new, 0.0 MiB reused)
  Hint: unnamed snapshots may be evicted under cache pressure; run `loom pin snap_01J9X5M2... --name <tag>` to keep permanently.
```

The developer inspects disk usage with `loom status` (aliased as `loom cache`),
which makes shared-chunk deduplication immediately legible by reporting both
**logical/referenced bytes** and **unique/reclaimable bytes** for every Tier 1
pin, Tier 2 workspace (`loom.lock`), and Tier 3 cached artifact:

```console
$ loom status
Store: ~/.loom/store/v1 | Physical chunks: 348.8 MiB | Evictable budget: 20.0 GiB (71.8 MiB used)

Tier 1 — Explicit Pins (never auto-evicted):
  NAME                 TARGET               LOGICAL / REF     UNIQUE / RECLAIMABLE
  acme-1.4.1-offline   blake3:4b10f8c3...       186.0 MiB                 0.0 MiB  (shared with ./loom.lock)
  exp-baseline         blake3:e52d9104...        94.0 MiB                18.5 MiB

Tier 2 — Live Project Lockfiles (protected while referenced on disk):
  WORKSPACE            ARTIFACTS            LOGICAL / REF     UNIQUE / RECLAIMABLE
  ~/repo/loom.lock     2 live                   258.5 MiB                72.5 MiB  (linux-sysroot unique)

Tier 3 — Evictable Cache (cost/frequency-ranked, remote caches evicted before unnamed local):
  KIND     REF                  LOGICAL / REF     UNIQUE / RECLAIMABLE
  remote   blake3:7c9e2a41...       184.2 MiB                29.8 MiB  (superseded toolchain-1_4_0)
  local    snap_01J9X5M2...          42.0 MiB                42.0 MiB  (unnamed ingest)
```

Notice how clear the accounting is: `acme-1.4.1-offline` references 186.0 MiB
logically, yet shows `0.0 MiB` unique/reclaimable because `./loom.lock` also
references `toolchain-1_4_1`. Similarly, `toolchain-1_4_0` references 184.2 MiB
logically, yet evicting it reclaims exactly `29.8 MiB` because 154.4 MiB of its
chunks are shared with `exp-baseline` and `toolchain-1_4_1`.

Under a tight `50 MiB` evictable budget, `loom gc --dry-run` verifies every
registered `loom.lock` on disk, prunes the stale `toolchain-1_4_0` lockfile root,
and evicts the superseded remote cache *before* touching the unnamed local
snapshot—leaving all Tier 1 pins, Tier 2 live lockfile roots, and shared chunks
untouched:

```console
$ loom gc --dry-run --cache-budget 50MiB
Verified lockfile_roots: 1 live (~/repo/loom.lock), 1 superseded reference pruned.
Store inventory (~/.loom/store/v1):
  Tier 1 pins (protected):       2 pins      (18.5 MiB unique)
  Tier 2 live loom.lock roots:   1 workspace (2 artifacts live)
  Tier 3 evictable cache:        2 entries   (71.8 MiB evictable; budget: 50.0 MiB)

GC plan (dry-run, no changes made):
  Evict Tier 3 (remote): blake3:7c9e2a41... (superseded toolchain-1_4_0)
    reclaimable chunks: 64 files (29.8 MiB)
    shared chunks kept: 318 files (154.4 MiB still referenced by Tier 1/Tier 2)
  Keep  Tier 3 (local):  snap_01J9X5M2... (42.0 MiB evictable; within 50.0 MiB budget)
  Protect Tier 1 & Tier 2 roots: acme-1.4.1-offline, exp-baseline, ~/repo/loom.lock

Summary: would reclaim 29.8 MiB across 64 chunks and 19 metadata objects.
```

Reclaiming a Tier 1 pin always requires an explicit user decision:

```console
$ loom unpin exp-baseline
Removed Tier 1 pin 'exp-baseline' (snap_01J9X4K8...) and its snapshots/snap_01J9X4K8....meta export.
Run `loom gc` to reclaim 18.5 MiB of unique chunks.
```

### The Five-Part Mental Model

1. **Recipes and locks live outside `~/.loom/store`.**
   `loom.toml` expresses *intent* (where to fetch bytes, which target OS
   `platforms` the artifact must support, and how to unpack or project it).
   `loom.lock` expresses *verified commitment* (exact source size and
   cryptographic digests, adapter/transform versions, computed portability facts,
   and the resulting RFC 0001 `tree_digest`). Because both files live in your
   repository—never inside the evictable store—wiping `~/.loom/store` never
   destroys the ability to reconstruct a pinned artifact.

2. **Logical identity never leaks local chunking.**
   In accordance with `ax:logical-identity-over-physical-layout`, `loom.lock`
   pins only the source byte digests, transform contract, portability facts, and
   output `tree_digest`. It omits FastCDC `profile_id`s, `ChunkMap` hashes,
   timestamps, and store paths. Two machines using different chunking
   strategies still agree on every byte of `loom.lock`.

3. **Platform compatibility is split into storage, declaration, and projection.**
   `~/.loom/store` can store any valid UTF-8 POSIX tree (RFC 0001 Tier A wire
   validity) on any OS; `loom.toml`'s `platforms` lets authors fail fast at
   `loom lock` time when an archive breaks declared targets while recording
   computed portability facts in `loom.lock`; and `loom checkout` enforces
   actual target-volume rules fail-closed before writing any file (RFC 0002).

4. **Byte acquisition and format interpretation are decoupled.**
   Fetching bytes from an HTTPS URL or local file is a pure transport concern
   that verifies size and cryptographic hash. Interpreting those bytes (`raw`,
   `gunzip`/`unzstd`, `untar`, `unzip`, `strip_prefix`, `subpath`) is a pure
   format concern that feeds a single fail-closed ingest pipeline. Every archive
   passes the exact same security checks before a single `Tree` is committed.

5. **Durability is a three-tier contract, not a `.loom-receipt` heuristic.**
   Loom divides store roots into three explicit tiers
   (`ax:explicit-durability-boundaries`):
   - **Tier 1 (Never auto-evict):** Explicit pins (`loom pin` / `loom unpin`,
     including named snapshots created via `--name <tag>`) and active in-flight
     operations (including RFC 0003 sync journals). Every Tier 1 pin exports an
     independent checksummed `snapshots/<id>.meta` file on disk so rebuilding an
     empty `catalog.sqlite` never loses Tier 1 state.
   - **Tier 2 (Live while referenced — `loom.lock` liveness roots):** Artifacts
     referenced by existing project `loom.lock` files on disk, tracked via weak
     path pointers in `catalog.sqlite` (`lockfile_roots`) and re-verified on
     disk during GC. Zero `.loom-receipt` files are ever written into checked-out
     output directories.
   - **Tier 3 (Budget-evictable cache):** Unreferenced remote recipe caches and
     unnamed local `ingest`/`sync` snapshots, ranked by a cost/frequency-aware
     policy (evicting remote-reconstructible caches before unnamed local
     snapshots) under a built-in `20 GiB` default cap with opportunistic bounded
     auto-GC.

## Reference-Level Explanation

### 1. Declarative Recipe Format (`loom.toml`)

In v1, Loom uses a **single project-level `loom.toml`** (`[artifacts.<name>]`
tables) paired with one sibling `loom.lock` in the same directory (multi-package
workspaces and standalone single-artifact recipe files are intentionally
deferred to *Future Possibilities*).

`loom.toml` is a UTF-8 TOML 1.0 document (parsed with the `toml` crate).
It declares one or more named artifacts using a closed, statically validated
schema:

```toml
schema = 1

[artifacts.<name>]
platforms = ["linux", "macos", "windows"] # optional; defaults to all three
source = { url = "https://..." }          # or { path = "relative/file.tar.zst" }
transforms = [
  { op = "unzstd" },
  { op = "untar" },
  { op = "strip_prefix", prefix = "acme-cc-1.4.0" },
  { op = "subpath", path = "bin" },
]
```

#### Schema Rules

- **`schema` (required `u32`):** Must equal `1` for this specification. Unknown
  schema versions fail closed with an upgrade diagnostic.
- **Artifact `<name>`:** Must satisfy RFC 0001's unified identifier rules:
  ASCII identifier matching `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$` (forbidding
  `:`, `/`, `\`, whitespace, and leading `-`, `.`, `_`), NOT a 64-character
  lowercase hex string (preventing digest collision), and NOT one of the
  reserved prefixes `blake3`, `b3`, `pin`, `lock`, or anything starting with
  `snap_`. This ensures `<ref>[:<subpath>]` parses unambiguously on the CLI.
- **`platforms` (optional array of strings):** Declares the target operating
  systems on which this artifact is intended to check out cleanly, using a
  Bundler/Cargo-style declared compatibility model. Allowed elements are
  `"linux"`, `"macos"`, and `"windows"`. If omitted, `platforms` defaults to
  `["linux", "macos", "windows"]`. Empty arrays, unknown platform strings, or
  duplicate entries fail closed during manifest validation.
- **`source` (required inline table):** Exactly one source variant:
  - `{ url = "<https-url>", sha256 = "sha256:<optional-64-hex>" }`: HTTPS URL.
    Plain `http://` URLs are rejected by default to prevent silent downgrade or
    in-transit tampering before lock time. An optional `sha256` field (accepting
    `"sha256:<64-lowercase-hex>"`, or bare 64-hex normalized to
    `"sha256:<64-hex>"` in `loom.lock`) lets authors transcribe an upstream
    release checksum directly into `loom.toml`; `loom lock` verifies it during
    resolution.
  - `{ path = "<project-relative-utf8-path>" }`: Local archive or raw file
    resolved relative to the directory containing `loom.toml`, using POSIX `/`
    separators. In v1, absolute paths and `..` components that escape outside
    the project root are forbidden fail-closed so `loom.toml` and `loom.lock`
    stay portable across machines. Useful for air-gapped builds or vendored
    upstream archives.
- **`transforms` (required array of tables):** An ordered, normalized pipeline
  transforming the acquired byte stream into a canonical RFC 0001 `Tree`. Every
  transform belongs to one of three phases, which must appear in strict phase
  order (`decompress* -> unpack -> tree*`):

| Phase | `op` | Parameters | Semantics |
| --- | --- | --- | --- |
| Decompress | `gunzip` | *(none)* | Streams through RFC 1952 `gzip` decoder (`flate2`, including multi-member streams). |
| Decompress | `unzstd` | *(none)* | Streams through RFC 8878 `zstd` decoder (`zstd`). |
| Unpack (exactly one) | `raw` | `filename: String` (required valid single RFC 0001 file name), `executable: bool` (default `false`) | Emits a root `Tree` containing one `File` entry with `filename` and `executable`. |
| Unpack (exactly one) | `untar` | *(none)* | Decodes POSIX ustar / PAX / GNU tar stream (`tar`) into canonical entries. |
| Unpack (exactly one) | `unzip` | *(none)* | Decodes ZIP archive (`zip`) via validated Central Directory. |
| Tree | `strip_prefix` | `prefix: String` (normalized relative path, no leading/trailing `/`, no `.` or `..`) | Removes leading `<prefix>/` from every entry path. Root `.`/`./`, ancestor directory entries along a multi-segment `<prefix>` (e.g., `a/` for `a/b`), and directory `<prefix>` itself become the virtual root; non-directory entries at an ancestor or unrelated paths outside `<prefix>` fail closed (Section 4). |
| Tree | `subpath` | `path: String` (normalized relative path) | Projects the directory at `<path>` as the new root `Tree`, discarding siblings outside `<path>`. Fails closed if `<path>` does not exist or is not a directory. |

Pipeline grammar validation runs **before** any network or disk I/O:

- At most one decompression step is permitted in v1 (chaining multiple
  decompressors such as `gunzip` -> `gunzip` is rejected as an expansion-bomb
  vector).
- Exactly one unpack step (`raw`, `untar`, or `unzip`) is required.
- `unzip` may not follow a streaming decompressor (`gunzip`/`unzstd`) because
  ZIP manages per-entry compression internally and requires seeking to the
  Central Directory.
- `strip_prefix` and `subpath` may only follow `untar` or `unzip` (not `raw`).
- Unknown keys in any table fail closed so typos cannot silently alter a recipe.

#### Recipe Normalization & `recipe_digest`

To detect drift between `loom.toml` and `loom.lock` without sensitivity to
comments or whitespace, Loom canonicalizes each artifact declaration into a
deterministic byte sequence (sorted `platforms` with the default populated,
source kind, canonical URL/path, optional declared `sha256`, and ordered
normalized transform descriptors with defaults populated) and hashes it with
BLAKE3 to produce `recipe_digest`.

### 2. Lockfile Format (`loom.lock`) and Platform Portability Facts

`loom.lock` is a machine-generated TOML 1.0 file written atomically (temp file +
fsync + rename) alongside `loom.toml`. Entries are sorted lexicographically by
artifact `name` so diffs remain minimal and deterministic in Git.

```toml
# This file is automatically @generated by Loom.
# Do not edit manually; run `loom lock` to update.
schema = 1

[[artifact]]
name = "toolchain-1_4_0"
recipe_digest = "blake3:2f8c44e9..."
platforms = ["linux", "macos", "windows"]

[artifact.source]
kind = "https"
url = "https://releases.example.com/acme-cc/acme-cc-1.4.0-aarch64-darwin.tar.zst"
size = 71722598
blake3 = "blake3:e3a71d0b..."
sha256 = "sha256:8f434346..."

[artifact.pipeline]
adapter_version = 1
steps = [
  { op = "unzstd", version = 1 },
  { op = "untar", version = 1 },
  { op = "strip_prefix", prefix = "acme-cc-1.4.0", version = 1 },
]

[artifact.output]
wire_version = 1
tree_digest = "blake3:7c9e2a41..."

[artifact.portability]
windows_invalid_names = false
case_collisions = false
unicode_normalization_collisions = false
has_symlinks = true
```

For local file recipes declared with `source = { path = "..." }` in
`loom.toml`, `[artifact.source]` records `kind = "path"` with a normalized
project-relative POSIX path (forbidding absolute paths and `..` escapes out of
the project root in v1):

```toml
[artifact.source]
kind = "path"
path = "vendor/acme-sdk-1.0.tar.zst"
size = 12345678
blake3 = "blake3:4a90bc12..."
sha256 = "sha256:9c12ef34..."
```

#### Bundler/Cargo-Style Platform Compatibility Contract

Platform compatibility spans three deliberately separated layers across RFCs
0001, 0002, and 0004:

1. **Storage validity (RFC 0001 wire `Tree`):** Any valid UTF-8 POSIX-style tree
   satisfying RFC 0001 Tier A invariants (non-empty names, valid UTF-8, no `.`,
   `..`, `/`, `\`, NUL, or exact-byte duplicate siblings) is universally
   storable in `~/.loom/store` on any OS—because chunks are named by BLAKE3 hex
   and `Tree` entries live inside `catalog.sqlite`. A developer on macOS or
   Windows can therefore lock, cache, and inspect a Linux cross-compilation
   sysroot or OCI layer without host-filesystem errors.
2. **Declared target compatibility (`loom lock`, this RFC):** During `loom lock`,
   after building the canonical post-transform `Tree`, Loom computes
   deterministic **portability facts** across every `Tree` entry (using a
   pinned Unicode standard version—Unicode 15.1 under `adapter_version = 1`—for
   simple case-folding and `NFC`/`NFD` normalization so computed facts never
   drift across host OSes or future crate updates; changing the Unicode table
   version requires bumping `adapter_version`):
   - `windows_invalid_names`: `true` if any entry name is a Windows reserved
     device name (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`,
     case-insensitively with or without extension), contains a Windows-forbidden
     character (`<`, `>`, `:`, `"`, `|`, `?`, `*`, or ASCII control bytes
     `0x00..=0x1F`), or ends with an ASCII space or `.`.
   - `case_collisions`: `true` if any single parent `Tree` contains two distinct
     entry names that collide under pinned-version ASCII or Unicode simple
     case-folding.
   - `unicode_normalization_collisions`: `true` if any single parent `Tree`
     contains two distinct UTF-8 byte sequences that collide under pinned-version
     Unicode `NFC`/`NFD` normalization (e.g., NFC `caf\u{00E9}` vs. NFD
     `cafe\u{0301}`).
   - `has_symlinks`: `true` if the `Tree` contains at least one `Symlink` entry
     (recorded as an informational fact for tooling and Windows privilege
     diagnostics).

   `loom lock` **fails fast during authoring** before writing `loom.lock` if the
   computed facts violate any platform declared in `platforms`:
   - If `"windows"` is declared: reject if `windows_invalid_names` or
     `case_collisions` is `true`.
   - If `"macos"` is declared: reject if `case_collisions` or
     `unicode_normalization_collisions` is `true` (protecting default
     case-insensitive APFS/HFS+ volumes).
   - If only `"linux"` is declared: all RFC 0001 Tier A valid trees are
     accepted, while the computed facts are still recorded verbatim in
     `[artifact.portability]` so downstream tooling and CI can inspect them
     without unpacking the tree.

   Because the diagnostic cites the exact offending paths and conflicting
   siblings, an author who accidentally omitted `platforms = ["linux"]`—or an
   upstream release that introduced an accidental case collision—catches the
   issue immediately on their own machine rather than breaking teammates on
   another OS.
3. **Target-volume projection (`loom checkout`, RFC 0002):** Regardless of
   `platforms`, `loom checkout` always validates the projected `Tree` (or
   subtree `<name>[:<subpath>]`) against the **actual target volume**
   fail-closed before writing any file. This honors case-sensitive APFS or
   NTFS per-directory case sensitivity where configured, and allows checking out
   a clean subtree such as `linux-sysroot:/usr/bin` even on macOS or Windows.

#### Lockfile Contracts

1. **Source commitment:** `source.kind` (`"https"` or `"path"`), `source.size`
   (`u64`), and `source.blake3` (`"blake3:<64-lowercase-hex>"`, matching RFC
   0001's canonical textual digest format) are mandatory. `source.sha256`
   (`"sha256:<64-lowercase-hex>"`) is always computed and recorded during
   streaming acquisition for external auditability and parity with upstream
   checksum files. For `kind = "path"`, `source.path` is the normalized
   project-relative POSIX path with no leading `/` and no `..` escape outside
   the project root.
2. **Adapter and transform versioning:** `pipeline.adapter_version` and each
   step's `version` pin the exact interpretation semantics (path validation,
   symlink normalization, tar/zip parser rules, backward-hardlink resolution,
   transform behavior, and the pinned Unicode version for `[artifact.portability]`
   facts). If a future Loom release changes an adapter's canonical output or
   portability-fact semantics, it bumps the version number rather than silently
   producing a different `tree_digest` or portability record for existing
   lockfiles.
3. **Output & portability commitment:** `output.wire_version` pins RFC 0001's
   `LOOM` framing version (`1`), `output.tree_digest` pins the exact root `Tree`
   digest (`"blake3:<64-lowercase-hex>"`, `kind = 1`), and
   `[artifact.portability]` pins the deterministic portability facts computed
   over that `Tree`.
4. **Explicitly excluded fields (`ax:logical-identity-over-physical-layout`):**
   `loom.lock` MUST NOT record `profile_id`, `ChunkMap` digests, chunk lists,
   local store paths, wall-clock timestamps, or host metadata. Rechunking local
   storage never invalidates `loom.lock`.
5. **Drift detection:** Commands that consume `loom.lock` (`loom fetch`,
   `loom checkout` resolving an artifact from `loom.lock`) recompute
   `recipe_digest` from `loom.toml` and verify it matches
   `artifact.recipe_digest`. If `loom.toml` changed without re-running
   `loom lock`, Loom fails closed with a diagnostic instructing the user to run
   `loom lock` (and `--frozen` in CI strictly rejects missing or drifted
   lockfiles).

#### Deterministic Rebuild Invariant

On a cold store (including immediately after `rm -rf ~/.loom/store`):

1. Read `loom.toml` and `loom.lock`; verify `recipe_digest` matches.
2. Check `~/.loom/store/v1/catalog.sqlite` for an existing `snapshots` row
   whose `root_tree_digest == output.tree_digest` with a complete, verified
   `snapshot_maps` closure. If present, durably upsert `lockfile_roots` (when
   inserting or changing `(lockfile_path, artifact_name) -> snapshot_id`) and
   reuse the cached snapshot directly (no network I/O).
3. On cache miss, fail closed if `--offline` was passed; otherwise acquire the
   source bytes, checking `size`, `blake3`, and `sha256` (if recorded).
4. Execute the exact locked `pipeline.steps` through the archive trust-boundary
   gate into the ingest sink, producing `computed_tree_digest` and recomputed
   portability facts.
5. Assert `computed_tree_digest == lock.output.tree_digest` **before**
   committing the `snapshots` (`origin = 'remote_recipe'`), `snapshot_maps`,
   `lockfile_roots`, and `usage` entries or touching any materialization target.
   Any mismatch aborts with a hard integrity error, leaving the catalog
   unmodified.

### 3. Decoupled Acquisition and Interpretation Architecture

Earlier Loom sketches sketched an `IngestSource` trait returning
`impl Iterator<Item = IngestEntry>`. In Rust, that shape fights the underlying
archive formats: `tar::Archive` exposes borrowing sequential entries tied to
the lifetime of the reader, while `zip::ZipArchive` requires random-access
`Read + Seek` over the Central Directory. Moreover, `impl Iterator` in a trait
is not object-safe and encourages allocating or buffering entries prematurely.

RFC 0004 replaces pull-based iterators with a **two-stage, statically
dispatched push pipeline**:

```text
+-----------------------+      +-------------------------+      +---------------------------+
| Stage A: Acquisition  |      | Stage B: Interpretation |      | Stage C: Trust Gate +     |
|                       |      |                         |      | Canonical Ingest Sink     |
| LocalFileSource       |----->| RawDecoder              |----->|                           |
| HttpsSource (ureq)    |      | TarDecoder (gz/zstd/id) |      | Path/Symlink/Dup Checks   |
|  + HashingReader      |      | ZipDecoder (spooled)    |      | Expansion Bomb Limits     |
|  + SizeLimit (Take)   |      |  + strip_prefix/subpath |      | FastCDC + BlobStore put   |
+-----------------------+      +-------------------------+      | Tree + ChunkMap Commit    |
                                                                +---------------------------+
```

#### Stage A: Byte Acquisition

Acquisition is responsible solely for obtaining a verified byte stream (or
verified seekable handle) while computing streaming `(size, blake3, sha256)`
digests and enforcing incremental resource ceilings (`max_compressed_bytes`,
connect timeout, read timeout, and bounded redirect count):

- **`LocalFileSource`:** Opens a regular file (rejecting FIFOs, sockets, and
  directories), wraps reads in `HashingReader` (computing streaming BLAKE3 and
  SHA-256 simultaneously without `mmap`, consistent with RFC 0002's `SIGBUS`
  avoidance), and enforces `max_compressed_bytes`.
- **`HttpsSource`:** Uses synchronous streaming HTTP/HTTPS via `ureq`, keeping
  Loom daemonless and free of an async runtime in MAP. Enforces the HTTPS
  scheme, system/webpki TLS verification, bounded redirects (rejecting
  HTTPS-to-HTTP downgrades and **stripping `Authorization` and `.netrc`-derived
  credential headers on any cross-origin redirect** where scheme, host, or port
  changes), connect/read timeouts, and `max_compressed_bytes`. If the server
  supplies `Content-Length` exceeding `max_compressed_bytes` (or disagreeing
  with a locked `source.size`), Loom aborts before downloading the body;
  however, the *streamed* byte count and cryptographic hashes remain the sole
  authoritative check.

#### Stage B: Format Interpretation & Fallible Visitor (`IngestSink`)

Instead of returning iterators of entry readers, format decoders accept a
mutable reference to a fallible visitor (`IngestSink`) via static enum dispatch
over `ArchiveFormat::{Raw, Tar, Zip}` and `Compression::{None, Gzip, Zstd}`—no
trait objects are required. The visitor exposes three fallible entry callbacks:
`visit_dir(path)`, `visit_file(path, executable, size_hint, reader)`, and
`visit_symlink(path, target)`. Each format handles I/O according to its
physical geometry:

- **`raw` (optional `gunzip`/`unzstd`):** Wraps `HashingReader` in a bounded
  decompressor (if configured) and calls `visit_file` once. Memory usage is
  $O(\text{max\_chunk\_size})$ (~2 MiB).
- **`tar` (optional `gunzip`/`unzstd`):** Purely sequential single-pass
  streaming using `tar` over `flate2` (multi-member `MultiGzDecoder`) or `zstd`.
  Each entry reader is wrapped in a bomb-accounting reader and streamed straight
  into `visit_file`, which runs FastCDC v2020 and writes loose chunks via
  `BlobStore::put_if_absent` (RFC 0002) on the fly. No temporary extraction
  directory is created.
- **Exact EOF verification for streaming decompressors (`gunzip` / `unzstd`):**
  Single-member decoders can stop reading the outer stream as soon as an inner
  frame trailer ends, leaving trailing bytes unhashed. For `gunzip`, Loom uses
  `MultiGzDecoder` (supporting valid concatenated multi-member gzip streams
  while rejecting malformed trailing garbage); for both `gunzip` and `unzstd`
  (and uncompressed `tar` after its end-of-archive blocks), once inner decoding
  finishes, Loom MUST explicitly drain and verify exact EOF on the outer
  `HashingReader`—rejecting unexpected trailing unconsumed bytes—so
  `source.size`, `source.blake3`, and `source.sha256` cover 100% of acquired
  bytes.
- **`zip` (`zip` crate):** A ZIP archive's authoritative table of contents (the
  Central Directory and End of Central Directory record) lives at the *end* of
  the file; local file headers may omit lengths (data descriptors) or disagree
  with the Central Directory in crafted archives. Streaming ZIP sequentially
  from local headers is therefore unsafe and explicitly forbidden.
  - For `LocalFileSource`, Loom hashes the file sequentially to verify exact
    `size`, `blake3`, and `sha256` (with pre-lock identity or stat-stability
    check), then seeks to `0` and opens `zip::ZipArchive` directly on the file
    handle.
  - For `HttpsSource`, Loom streams the HTTP body through `HashingReader` into a
    bounded temporary spool file (created via `tempfile`, automatically unlinked
    on drop), defaulting to `~/.loom/store/v1/tmp/` (swept by `loom gc` on
    crash). Because unpacked file payloads stream independently into
    `BlobStore`—unlike RFC 0002's chunk staging, which requires same-volume
    atomic rename—Loom honors `LOOM_TMPDIR` to redirect HTTPS ZIP spool files
    onto an alternate scratch volume when `~/.loom` resides on a tight home
    partition. The default spool cap matches `max_compressed_bytes` (`4 GiB`).
    Once EOF is reached, Loom verifies exact `source.size`, `source.blake3`, and
    `source.sha256` (for locked fetches), opens `ZipArchive` over the verified
    spool file, and pushes every Central-Directory entry through `IngestSink`.
  - **ZIP header consistency & compression methods:** While decoding each entry,
    Loom verifies consistency between Central Directory metadata and the Local
    File Header (entry name, compression method, CRC-32, and sizes—accounting
    for data-descriptor flags), rejects unsupported compression methods
    (permitting standard `Stored` and `Deflate` in v1) and encrypted entries
    fail-closed, and bounds `S_IFLNK` symlink target reads by `max_path_bytes`
    before buffering.

#### Stage C: Staged Commit Semantics

As `IngestSink` receives entries, it validates every trust boundary, resolves
valid backward-referencing TAR internal hardlinks (after `strip_prefix` and
before `subpath`), applies `strip_prefix` / `subpath`, streams regular file
payloads into loose chunks via `BlobStore::put_if_absent` (RFC 0002)—with empty
files (`size == 0`) recording `file_digest = BLAKE3(b"")` and exempt from
requiring a `ChunkMap` object or `snapshot_maps` row per RFC 0001/0002—and
builds an in-memory canonical directory graph and `ChunkMap` table.

Because loose chunks are immutable and content-addressed, writing chunks during
streaming cannot corrupt any existing store state if the archive later fails a
trust check, platform compatibility check, or hash mismatch at the final byte;
any orphaned chunks are cleanly reclaimed by `loom gc`. Only after:

1. the entire archive stream reaches clean EOF and the outer `HashingReader` is
   drained to exact EOF (verifying trailing tar/gzip/zstd checksums and
   rejecting unexpected trailing bytes),
2. the acquired `(size, blake3, sha256)` matches `loom.lock` (when locked),
3. every path, symlink, duplicate, entry-type, hardlink, and expansion invariant
   holds,
4. during `loom lock`, computed portability facts satisfy every platform
   declared in `loom.toml` (`platforms`), and
5. `computed_tree_digest` matches `loom.lock` (when locked),

does Loom serialize all `Tree` and `ChunkMap` objects in RFC 0001 binary wire
format and commit them in a single SQLite transaction (`synchronous=FULL`)
alongside the unified `snapshots` (`origin = 'remote_recipe'`), `snapshot_maps`,
`lockfile_roots`, and `usage` rows (RFC 0002).

### 4. Archive Trust Boundaries (Fail-Closed)

Remote archives are untrusted input. Every universal security and structural
rule below is enforced **before** committing any `Tree` object to the catalog or
writing to any target directory (while OS-specific portability rules—Windows
reserved names/characters, case-folding collisions, and Unicode NFC/NFD
collisions—are evaluated against declared `platforms` during `loom lock` as
specified in Section 2 and against the actual target volume during
`loom checkout` per RFC 0002):

1. **Path canonicalization, root `.`/`./`, `strip_prefix` ancestors, & traversal rejection (RFC 0001 Tier A wire validity):**
   - Reject non-UTF-8 paths (v1 portable profile per RFC 0001), empty paths, NUL
     bytes, and backslashes (`\`).
   - Reject absolute paths (leading `/` or Windows drive prefixes such as `C:`
     or UNC prefixes).
   - Normalize a benign leading `./` wrapper *before* `strip_prefix`, and treat
     a standalone root directory entry `.` or `./` (as emitted by `tar -C dir .`)
     as the virtual root rather than failing closed; reject internal `./` or
     any `..` component unconditionally.
   - For multi-segment `strip_prefix = "a/b"`, allow ancestor directory entries
     (`a/`, `a/b/`) as virtual root ancestors while rejecting non-directory
     entries at an ancestor (e.g., a file or symlink named `a`) or any
     unrelated path outside `a/b/` fail-closed.
   - Enforce `max_path_bytes` (default `4096`) and `max_path_depth` (default
     `128`).
2. **Exact duplicate and path/directory conflict rejection:**
   - Reject duplicate exact-byte file or symlink paths (never allow a later
     archive entry to silently overwrite an earlier one).
   - Reject path/directory conflicts (e.g., regular file `a/b` alongside file
     `a/b/c`).
   - Detect case-folding sibling collisions, Unicode `NFC`/`NFD` sibling
     collisions, and Windows-invalid names deterministically on the final `Tree`
     to enforce `loom.toml`'s declared `platforms` (Section 2) without blocking
     legitimate Linux-only sysroots (`platforms = ["linux"]`) from being stored
     in `~/.loom/store`.
3. **Symlink escape validation (lexical & symlink-chain containment):**
   - Reject absolute symlink targets (starting with `/`, `\`, or drive letter)
     and backslashes (`\`) in wire symlink targets (matching RFC 0001's
     canonical POSIX `/` symlink target rule).
   - Reject symlink entries whose target contains NUL bytes or exceeds
     `max_path_bytes` (for ZIP `S_IFLNK` entries, enforce `max_path_bytes` as a
     hard read ceiling before buffering the target payload).
   - Enforce both lexical depth containment and RFC 0001's symlink-chain
     containment within the **post-transform** (`strip_prefix` / `subpath`)
     root: resolve intermediate symlink components inside the resulting `Tree`
     using a bounded hop limit (default `40`) and cycle detection, rejecting
     symlink cycles or any resolved path that ever drops below root depth `0`
     at any intermediate step (e.g., `a/../../a/file` or a two-symlink chain
     `a/b -> ..` followed by `a/b/../../escape`).
4. **Entry type normalization, TAR headers, & backward internal hardlink resolution:**
   - Permit regular files (normalized to RFC 0001's frozen executable-bit rule:
     `executable = (mode & 0o100) != 0`, owner-execute bit matching Git so
     `loom ingest` of an unpacked tarball and `loom lock` of the same tarball
     always produce identical `Tree` digests), directories, symlinks, and valid
     backward-referencing TAR internal hardlinks (`EntryType::Link`).
   - Allow and safely skip POSIX PAX global extended headers
     (`EntryType::XGlobalHeader`, typeflag `'g'`, routinely emitted by
     `git archive`) while continuing to reject unsupported entry types.
   - Inspect PAX extended headers on `EntryType::Regular` entries and **reject
     any `GNU.sparse.*` key fail-closed** (in addition to rejecting
     `EntryType::GNUSparse` headers), preventing sparse tarballs from silently
     unpacking raw sparse-map metadata as file payload.
   - **Backward-referencing TAR internal hardlinks (`EntryType::Link`):**
     Real-world toolchain tarballs (such as LLVM/Clang and Git releases) encode
     identical binaries (`clang`/`clang++`, `git`/`git-upload-pack`) via
     internal TAR hardlinks. To ingest these tarballs cleanly while strictly
     upholding `ax:independence-over-aliasing`, hardlink resolution runs
     **after `strip_prefix` and before `subpath`**:
     - Validate the hardlink's `link_name` through the exact same path
       canonicalization and `strip_prefix` rules as entry paths, rejecting
       absolute, escaping (`..`), non-UTF-8, or external targets fail-closed.
     - Look up the post-`strip_prefix` `link_name` in the table of regular
       files already decoded earlier in the same TAR stream (before `subpath`
       pruning, so a hardlink inside `subpath` targeting a file outside
       `subpath` still resolves cleanly). If found, emit an **independent RFC
       0001 `File` entry** reusing the target's exact `(file_digest, size,
       executable, map_digest)` without re-reading payload bytes or recording
       any hardlink group on the wire. On checkout, both paths materialize as
       independent CoW clones or copies sharing the underlying store chunks.
     - Account the resolved `size` toward `max_uncompressed_bytes` (logical
       output ceiling) so a crafted TAR cannot use thousands of hardlinks to a
       large file as a checkout amplification bomb.
     - Reject forward-referencing hardlinks (target not yet seen in the
       sequential stream), self-links, and hardlinks targeting directories or
       symlinks fail-closed.
   - Reject FIFOs, character devices, block devices, Unix domain sockets,
     GNU/PAX sparse headers (`EntryType::GNUSparse` or PAX `GNU.sparse.*`), GNU
     multi-volume headers, and encrypted or unsupported-compression ZIP
     entries.
   - Discard `uid`/`gid`, `mtime`, ACLs, and xattrs during portable `Tree`
     construction (`ax:logical-identity-over-physical-layout`).
5. **Decompression & expansion bomb limits:**
   Every byte produced by a decompressor or archive entry updates monotonic
   counters checked on every read buffer:
   - `max_compressed_bytes`: cap on acquired source bytes (default `4 GiB`).
   - `max_uncompressed_bytes`: cap on total uncompressed payload bytes (including
     resolved hardlink logical bytes) across the entire archive (default
     `16 GiB`).
   - `max_expansion_ratio`: cap on `uncompressed_bytes / max(compressed_bytes,
     16 MiB)` (default `100.0`). The `16 MiB` floor prevents false positives on
     tiny, highly compressible archives (e.g., a 10 KiB tarball of text).
   - `max_entries`: cap on total entries including directories and symlinks
     (default `500_000`).
   - Exceeding any ceiling aborts decoding immediately—before reading the rest
     of the stream—and returns a structured `miette` diagnostic showing the
     triggered limit and how to raise it explicitly if a legitimate giant
     archive requires it.

### 5. Three-Tier Durability Model, Lockfile Liveness, and Unified Catalog Schema

RFC 0002 defines `~/.loom/store/v1/catalog.sqlite` (`rusqlite` bundled, WAL
mode, `synchronous=FULL`, `foreign_keys=ON`, `PRAGMA fullfsync = ON` on macOS,
and `?immutable=1` read-only store support) alongside checksummed
`snapshots/<id>.meta` rebuild exports. RFC 0004 builds directly on RFC 0002's
**single unified logical catalog schema** to enforce Loom's three-tier
durability contract (`ax:explicit-durability-boundaries`) while preserving
RFC 0002's empty-database rebuild guarantee for every Tier 1 pin:

| Tier | Members | Authoritative Source of Truth | On-Disk `.meta` Backup | Eligible for Budget Auto-Eviction? | Lifecycle / Removal |
| --- | --- | --- | --- | --- | --- |
| **Tier 1 — Never Auto-Evict** | Explicit pins (`loom pin <ref> [--name <tag>]`), named local snapshots (`loom ingest/sync --name <tag>`), and active in-flight ops (`journal/*.loom-journal`) | `~/.loom/store/v1/` (`snapshots/<id>.meta` + chunks) | **Yes** (mandatory before SQLite commit) | **Never** | Explicit `loom unpin <name\|id>`, then `loom gc` (or recovery completion for journals) |
| **Tier 2 — Live While Referenced** | Snapshots referenced by existing project `loom.lock` files on disk (`lockfile_roots`) | External project `loom.lock` on disk | No (rebuildable from `loom.lock`) | **Never while referenced** | Drops automatically into Tier 3 when `loom.lock` is deleted or supersedes `tree_digest` |
| **Tier 3 — Budget-Evictable Cache** | Unreferenced remote recipe snapshots (`origin = 'remote_recipe'`, Band A) and unnamed local `ingest`/`sync` snapshots (Band B) | Local cache only (Band A rebuildable if lockfile restored from Git; Band B local-only) | No | **Yes** (cost/frequency-aware under `20 GiB` default cap; Band A before Band B) | Opportunistic auto-GC or `loom gc [--prune-cache]` |

Any artifact—local snapshot *or* remote recipe tree—can be explicitly promoted
into Tier 1 via `loom pin <ref> [--name <tag>]` for guaranteed offline
availability. When an unnamed local snapshot is created via `loom ingest` or
`loom sync` without `--name`, Loom prints a concise one-line hint telling the
user how to run `loom pin <id> --name <tag>` if they want Tier 1 permanence.

#### Unified Logical Catalog Contracts (Shared with RFC 0002 & RFC 0003)

Rather than maintaining parallel recipe-cache tables, remote recipe artifacts
live in RFC 0002's exact same snapshot model (with canonical
`snap_<26-char-UPPERCASE-ULID>` identifiers, and every foreign key into
`objects(kind, digest, bytes)` using composite `(kind, digest)` with `kind = 1`
for `Tree` or `kind = 2` for `ChunkMap`):

- **`snapshots(snapshot_id, root_tree_digest, origin, created_at, logical_bytes, recipe_digest, source_summary)`**
  — Single unified table for all snapshots (`origin IN ('local_ingest',
  'local_sync', 'remote_recipe')`), with `(1, root_tree_digest)` referencing
  `objects(kind, digest)`. Remote recipe fetches commit an `origin =
  'remote_recipe'` row populated with `recipe_digest` and `source_summary`.
- **`snapshot_maps(snapshot_id, file_digest, map_digest)`** — Exact 1-to-1
  `ChunkMap` pinning for every non-empty file in every snapshot (local *or*
  remote), with `(2, map_digest)` referencing `objects(kind, digest)`.
- **`pins(pin_id, snapshot_id, name UNIQUE NULLABLE, state IN ('reserved', 'active'), op_uuid NULLABLE, pinned_at)`**
  — Tier 1 explicit pins and RFC 0003 sync tag reservations. All read/lookup
  paths filter `state = 'active'`; name uniqueness and GC protection cover both
  `'reserved'` and `'active'` rows.
- **`lockfile_roots(lockfile_path, artifact_name, snapshot_id, tree_digest, recipe_digest, last_seen_at)`**
  — Tier 2 weak liveness pointers with primary key `(lockfile_path,
  artifact_name)`. Each row references a concrete `snapshot_id` in `snapshots`
  (so Tier 2 unambiguously inherits that snapshot's exact `snapshot_maps`
  closure!) as well as `(1, tree_digest)` in `objects(kind, digest)`. Updated
  when `loom lock`, `loom fetch`, or `loom checkout` inserts or changes a
  project's `(lockfile_path, artifact_name) -> snapshot_id` mapping (replacing
  stale rows for that `lockfile_path`).
- **`usage(snapshot_id, last_used_at, use_count, decayed_freq, acquisition_cost)`**
  — Tier 3 cost/frequency-aware (GDSF) eviction telemetry keyed by
  `snapshot_id`, covering both remote recipe snapshots (Band A, where
  `acquisition_cost` reflects fetch/decode weight such as compressed bytes plus
  fixed network overhead) and unnamed local snapshots (Band B).
- **Rebuildable relational indexes (RFC 0002):** `tree_edges`, `map_chunks`,
  and `chunk_map_index`, derived solely from `objects` and maintained/swept by
  both `loom gc` and `loom catalog rebuild`.

#### Tier 1 Disaster Recovery (`snapshots/<id>.meta`)

Every Tier 1 pin—whether created via `loom ingest --name <tag>`,
`loom sync --name <tag>`, or `loom pin <ref> [--name <tag>]` (including pinning
a remote recipe snapshot)—follows RFC 0002 / RFC 0003's strict write-order
invariant: write and verify chunks first, atomically write and fsync
`~/.loom/store/v1/snapshots/<id>.meta` (containing the canonical `Tree` +
`ChunkMap` closure, `snapshot_maps`, and all active/reserved pin entries
`{name, state, op_uuid}` for that snapshot) second, write any RFC 0003
`journal/<op-uuid>.loom-journal` third, and commit `catalog.sqlite` last.

If `catalog.sqlite` is ever wiped and rebuilt via `loom catalog rebuild`
(RFC 0002), Loom restores `objects`, `tree_edges`, `map_chunks`,
`chunk_map_index`, `snapshots`, `snapshot_maps`, and `pins` from
`snapshots/*.meta` plus any live `journal/*.loom-journal` files. Tier 2
`lockfile_roots` re-register transparently on the next `loom fetch` or
`loom checkout` in each project, and Tier 3 cache rows rebuild on demand from
`loom.lock`.

When a user explicitly runs `loom unpin <name|id>`:
- If other Tier 1 pins remain on that `snapshot_id`, Loom atomically rewrites
  `snapshots/<id>.meta` (temp + fsync + rename) *before* committing the SQLite
  `pins` deletion so the on-disk `.meta` ledger remains authoritative.
- If the last pin on `snapshot_id` is removed, Loom deletes the `pins` row in
  `catalog.sqlite` first and then unlinks `snapshots/<id>.meta`. If the
  underlying snapshot is still referenced by a live `loom.lock`, it seamlessly
  remains protected in Tier 2; otherwise it becomes eligible for Tier 3
  collection by `loom gc`.

#### Durable `lockfile_roots` Upserts vs. Advisory `usage` Accounting

Loom strictly separates durable Tier 2 liveness registration from best-effort
Tier 3 usage telemetry (`loom checkout`, `loom fetch` cache hit):

- **Durable `lockfile_roots` upsert:** Written **only when inserting or
  changing** `(lockfile_path, artifact_name) -> snapshot_id` (skipped as a
  no-op when the row already matches on warm cache hits). On writable stores,
  this write uses SQLite's normal busy timeout and is **never** silently
  dropped on `SQLITE_BUSY` so Tier 2 protection is always durable once
  acknowledged. On read-only stores (opened with `?immutable=1` per RFC 0002),
  `lockfile_roots` writes are skipped cleanly without error.
- **Advisory `usage` updates:** Updates to `usage` (`last_used_at`,
  `use_count`, `decayed_freq`) are buffered in memory per invocation and
  flushed in a single short SQLite WAL write transaction under a bounded
  `50 ms` busy timeout *after* materialization succeeds under RFC 0002's
  shared `flock`. If the store is read-only (`?immutable=1`) or SQLite reports
  `SQLITE_BUSY`, the advisory telemetry update is skipped cleanly with a debug
  trace—a missed usage touch must never fail a checkout.
- Loom **never** writes `.loom-receipt` files into checked-out output
  directories and **never** walks working trees during GC.

### 6. GC Reachability Graph, Cost/Frequency Eviction, Disk Transparency, and Concurrency

#### Live `loom.lock` Verification (Tier 2 Pruning)

At the start of every GC pass (including `loom gc --dry-run`), Loom inspects
each distinct `lockfile_path` in `lockfile_roots`:

1. **File missing (`ENOENT` / `NotFound`):** The project was deleted or moved.
   Mark all `lockfile_roots` rows for `lockfile_path` as stale and prune them
   (on mutating GC).
2. **File exists and parses as valid `loom.lock`:** Compare its current
   `[[artifact]]` `(name, output.tree_digest)` entries against the recorded
   rows for `lockfile_path`. Keep every matching `(lockfile_path,
   artifact_name, tree_digest)` in $R_{\text{tier2}}$ and prune any removed or
   superseded row.
3. **Transient I/O error (e.g., permission denied or unmounted external volume)
   or corrupt lockfile:** Emit a warning identifying `lockfile_path` and treat
   the recorded rows conservatively (retain them for this pass rather than
   silently evicting an artifact belonging to a temporarily unmounted volume).

Because superseded or deleted lockfiles drop out of `lockfile_roots`
automatically, their `snapshots` (`origin = 'remote_recipe'`) rows naturally
fall into Tier 3 without requiring any manual cleanup command.

#### Complete Reachability Graph

Garbage collection computes the live root set $R$ as the union of the three
tiers:

$$R = R_{\text{tier1}} \cup R_{\text{tier2}} \cup R_{\text{tier3\_retained}}$$

where:

1. **$R_{\text{tier1}} = R_{\text{pins}} \cup R_{\text{in\_flight\_ops}}$:**
   - Every Tier 1 pin row in `pins` with `state IN ('reserved', 'active')`
     (named snapshots, explicit `loom pin` entries, and in-flight sync
     reservations).
   - Any active recovery journal in `~/.loom/store/v1/journal/*.loom-journal`
     (RFC 0003), ensuring an interrupted `loom sync` pending recovery can never
     lose its backing snapshot chunks.
   - **Reconciling `snapshots/*.meta` under `LOCK_EX`:** Before sweeping, GC
     scans `~/.loom/store/v1/snapshots/*.meta`:
     - If `snapshots/<id>.meta` exists for a `snapshot_id` **already present in
       `catalog.sqlite` with zero `'active'`/`'reserved'` pins and no live
       `.loom-journal` referencing it**, it is a known leftover from an
       interrupted `loom unpin` or unnamed sync cleanup—GC verifies its
       checksum and cleanly unlinks the stale `.meta` file.
     - If `snapshots/<id>.meta` exists for a `snapshot_id` **missing from
       `catalog.sqlite`** (indicating catalog loss or an interrupted ingest/pin
       commit), GC **fails closed** and directs the user to run
       `loom catalog rebuild` rather than deleting chunks referenced by that
       `.meta` file.
2. **$R_{\text{tier2}} = R_{\text{live\_lockfiles}}$:** Every concrete
   `snapshot_id` referenced by at least one verified-live `lockfile_roots`
   entry (unambiguously pinning its `root_tree_digest` and `snapshot_maps`
   closure).
3. **$R_{\text{tier3\_retained}}$:** The subset of Tier 3 `snapshots` rows
   (unreferenced `origin = 'remote_recipe'` snapshots and unnamed unpinned
   local `origin IN ('local_ingest', 'local_sync')` snapshots) retained under
   the evictable budget policy below.

From every root snapshot $r \in R$, GC traverses the complete RFC 0001 / RFC
0002 object graph using SQLite recursive CTEs over `tree_edges`,
`snapshot_maps`, and `map_chunks`:

```text
root snapshot (Tier 1 pin / .loom-journal | Tier 2 live lockfile_roots | Tier 3 retained)
  │
  ├──► root Tree (objects: kind = 1)
  │      └──► recursive child Directory Trees (kind = 1)
  │             └──► File entries (file_digest)
  │
  └──► snapshot_maps selections (objects: kind = 2, map_digest)
         └──► ordered chunks (chunk_digest) -> chunks/xx/<blake3>
```

Pinning exact `map_digest` selections per snapshot in `snapshot_maps`
guarantees deterministic reachability even when multiple chunking profiles
coexist in the store for the same `file_digest`: an old `ChunkMap` (and any
chunks unique to it) becomes collectible as soon as no live snapshot pins that
`map_digest`.

#### Shared-Chunk Preservation Proof

Let $C(r)$ denote the set of chunk digests reachable from root snapshot $r$.
Let $P = \bigcup_{r \in R_{\text{tier1}} \cup R_{\text{tier2}}} C(r)$ be the
non-evictable chunk set protected by Tier 1 pins, active `.loom-journal` files,
and Tier 2 live `loom.lock` files, and let $K = R_{\text{tier3\_retained}}$ be
the retained Tier 3 snapshots. GC computes the deletion candidate set solely
as:

$$\text{SweepChunks} = \text{StoredChunks} \setminus \left(P \;\cup\; \bigcup_{k \in K} C(k)\right)$$

For any evicted Tier 3 snapshot $e \notin K$ and any chunk $c \in C(e)$ that is
also referenced by any Tier 1 pin, any Tier 2 live `loom.lock`, or any retained
Tier 3 snapshot, $c \in P \cup \bigcup_{k \in K} C(k)$, therefore
$c \notin \text{SweepChunks}$. Evicting $e$ can *only* reclaim chunks whose
sole live references were evicted Tier 3 snapshots or already-unreferenced
orphans.

#### Built-In Default Budget and Cost/Frequency-Aware Eviction

Loom ships with a **built-in default evictable cache cap of `20 GiB`**
(overridable via `cache.budget` in `~/.loom/config.toml` or CLI flag
`--cache-budget <size>`). The budget governs **Tier 3 evictable store bytes**—the
physical byte sum of chunks (and metadata objects) reachable from Tier 3
snapshots that are *not* already in the Tier 1 + Tier 2 protected set $P$:

1. Compute the protected chunk set $P = \bigcup_{r \in R_{\text{tier1}} \cup R_{\text{tier2}}} C(r)$.
2. Compute the Tier 3 evictable chunk set
   $U = \left(\bigcup_{e \in \text{Tier3}} C(e)\right) \setminus P$, per-chunk
   reference counts $\text{refcount}_U(c)$ across remaining Tier 3 snapshots,
   and the physical byte sum `evictable_bytes`.
3. If `evictable_bytes <= budget`, retain all Tier 3 snapshots.
4. Otherwise, partition Tier 3 into two strict eviction bands (excluding any
   snapshot created or touched by the currently executing command):
   - **Band A — Unreferenced remote recipe snapshots** (`origin =
     'remote_recipe'`, evicted first because they remain deterministically
     reconstructible if an old `loom.lock` is checked out from Git history).
   - **Band B — Unnamed local `ingest`/`sync` snapshots** (`origin IN
     ('local_ingest', 'local_sync')` with no row in `pins`, evicted only after
     Band A is exhausted and `evictable_bytes` still exceeds `budget`).
5. Within each band, rather than pure LRU—which suffers from scan pollution when
   a single one-off multi-gigabyte dataset fetch evicts small, frequently-used
   toolchains—Loom ranks candidates using a **cost/frequency-aware** score from
   the Greedy-Dual-Size-Frequency (GDSF) family with **fractional attributed
   bytes** over $U$:

   $$\text{attributed\_bytes}(e) = \sum_{c \,\in\, C(e) \cap U} \frac{\text{len}(c)}{\text{refcount}_U(c)}$$

   $$\text{score}(e) = L + \frac{f_{\text{decayed}}(e) \cdot \text{cost}(e)}{\max(\text{attributed\_bytes}(e),\, \text{size\_floor})}$$

   where $L$ is a monotonically increasing inflation clock updated to the
   evicted entry's score on each eviction (capturing recency),
   $f_{\text{decayed}}(e)$ is the exponentially decayed access frequency from
   `usage`, and $\text{cost}(e)$ reflects `usage.acquisition_cost`. Using
   fractional attributed bytes (recomputed dynamically as evictions decrement
   $\text{refcount}_U(c)$ in $U$) avoids a subtle deduplication pathology: if
   two large, nearly identical Tier 3 snapshots share 99% of their chunks in
   $U$, a naive `unique_bytes` denominator would value both near `0` and cause
   both to resist eviction with artificially huge scores; fractional
   attribution divides shared Tier 3 chunk cost across the entries holding
   them and smoothly shifts full weight to the remaining sibling once the first
   is evicted. Entries with the lowest $\text{score}(e)$ are evicted first
   (breaking ties by `(last_used_at ASC, created_at ASC, snapshot_id ASC)`),
   decrementing $\text{refcount}_U(c)$ over $U$ (and freeing chunks whose
   $\text{refcount}_U(c)$ hits `0`) until `evictable_bytes <= budget` or Tier 3
   is empty.

If Tier 1 pins and Tier 2 live `loom.lock` roots alone occupy more disk space
than `budget`, `evictable_bytes` drops to `0` after draining Tier 3 and GC stops
without touching any Tier 1 or Tier 2 root, reporting each tier's footprint
separately so the user sees immediately why disk usage remains above the
evictable cap.

#### Disk-Cost Transparency (`loom status` / `loom cache`)

Deduplication makes naive per-artifact sizes misleading: summing logical sizes
double-counts shared chunks, while showing only global store size hides which
workspace or pin is actually holding disk space.

`loom status` (and its alias `loom cache`) MUST surface **two numbers** for
every Tier 1 pin, every Tier 2 live `loom.lock` workspace, and every Tier 3
cached artifact:

1. **Logical / referenced bytes:** Total logical file bytes of the `Tree`(s)
   referenced by that root or workspace (with total physical store chunks shown
   in the store header).
2. **Unique / reclaimable bytes:**
   $$\text{UniqueBytes}(G) = \sum_{c \,\in\, C(G) \setminus \bigcup_{r \in R \setminus G} C(r)} \text{len}(c)$$
   the exact physical chunk bytes in `~/.loom/store` that would be freed if that
   pin, workspace, or cached artifact *alone* were removed while all other live
   roots remained intact.

This two-column contract ensures shared chunks are immediately legible without
forcing users to guess how much space unpinning an artifact or deleting an old
repository will actually reclaim.

#### Locking, Deletion Ordering, and Crash Safety

GC coordinates with all readers and writers through RFC 0002's OS `flock` at
`~/.loom/store/v1/lock` (following RFC 0002 / RFC 0003's lock discipline: read
commands acquire `LOCK_SH` first, inspect `journal/` non-mutatingly, and never
attempt in-place `LOCK_SH -> LOCK_EX` upgrades, instead releasing `LOCK_SH`
before acquiring `LOCK_EX` and re-checking catalog state if recovery or a cold
fetch is needed):

- **Read commands** acquire a **shared** lock (`LOCK_SH`) for the full duration
  of catalog lookup and chunk materialization.
- **Explicit `loom gc`** acquires an **exclusive** lock (`LOCK_EX`), ensuring
  zero active readers can observe unlinked chunks and zero concurrent writers
  can race reachability calculation.
- **Strict delete-references-before-blobs ordering:**
  1. Reconcile `snapshots/*.meta` (cleaning up verified stale `.meta` files for
     catalog-present unpinned snapshots with no live `.loom-journal`, and
     failing closed to `loom catalog rebuild` if any `.meta` file's
     `snapshot_id` is missing from `catalog.sqlite`), collect active
     `journal/*.loom-journal` roots, and verify `lockfile_roots` on disk.
  2. In a single SQLite transaction (`synchronous=FULL`), prune stale
     `lockfile_roots` rows, delete evicted Tier 3 `snapshots` rows (cascading
     their `snapshot_maps` and `usage` rows), and delete unreachable `objects`
     (`Tree` and `ChunkMap`) along with their `tree_edges`, `map_chunks`, and
     `chunk_map_index` rows (so GC never leaks dangling `chunk_map_index`
     references).
  3. **Only after** the SQLite commit succeeds, unlink the computed
     `SweepChunks` files from `chunks/xx/<blake3>` and remove orphaned temp
     files in `tmp/` (safe because `LOCK_EX` guarantees no active writer owns
     any file in `tmp/`).
  - *Crash property:* If Loom is killed after step 2 but before step 3 finishes,
    the store remains 100% consistent: no committed root references any deleted
    chunk, and the next `loom gc` sweeps the remaining orphan chunk files.
- **`loom gc --dry-run`:** Executes the exact same `lockfile_roots` check,
  reachability query, and cost/frequency eviction simulation under `LOCK_SH`
  without mutating SQLite or unlinking files, printing Tier 1 pins protected,
  Tier 2 live lockfile roots preserved (and stale lockfiles detected), Tier 3
  snapshots slated for eviction, shared chunks kept, and exact reclaimable
  object/chunk counts and bytes.

#### Opportunistic Bounded Auto-GC vs. Explicit `loom gc`

Because Tier 1 pins and Tier 2 live `loom.lock` roots are strictly protected,
Loom enables **opportunistic bounded auto-GC out of the box** under the `20 GiB`
default evictable budget (overridable or disableable in `~/.loom/config.toml`):

- At the end of cache-populating mutators (`loom lock`, `loom fetch`, cold
  `loom checkout` fetch phase, `loom ingest`, and `loom sync` *only after
  post-swap `.loom-journal` deletion*), **reusing the mutator's already-held
  `LOCK_EX`** (never opening a second file handle or calling
  `try_lock_exclusive`, which would self-deadlock on the same process's lock),
  Loom queries the fast in-DB Tier 3 logical byte sum
  (`SUM(snapshots.logical_bytes)` over unpinned, unreferenced Tier 3 snapshots)
  in `catalog.sqlite`.
- If that Tier 3 sum exceeds the **high-water mark** (`1.10 × budget`), Loom
  verifies `lockfile_roots`, computes exact physical `evictable_bytes` over $U$,
  and—if physical `evictable_bytes` still exceeds the high-water mark—runs a
  bounded Tier 3 sweep targeting the **low-water mark** (`0.90 × budget`,
  hysteresis avoiding thrashing on every command), evicting Band A before Band
  B and unlinking only newly orphaned chunks before releasing `LOCK_EX`.
- Explicit `loom gc` acquires `LOCK_EX`, prunes stale `lockfile_roots`, sweeps
  all orphaned objects, `chunk_map_index` entries, chunks, and stale `tmp/`
  files unconditionally, and accepts `--dry-run`, `--cache-budget <size>`, and
  `--prune-cache` (evict all Tier 3 snapshots down to 0 bytes while preserving
  every Tier 1 pin, live `.loom-journal`, and Tier 2 live `loom.lock` root).

### 7. Unified CLI Surface Summary (*Tentative*)

To keep Loom's workflow ergonomic and Cargo-like, RFCs 0002–0004 converge on a
single unified verb set covering declarative resolution (`loom lock` /
`loom fetch`), local snapshotting and materialization (`loom ingest` /
`loom sync` / `loom checkout`), explicit durability (`loom pin` / `loom unpin`),
inspection and verification (`loom status` / `loom cache` / `loom verify`),
recovery (`loom recover` / `loom catalog rebuild`), and collection (`loom gc`).
Because verb ergonomics benefit from daily dogfooding, this surface is marked
*tentative* for Stage 3 validation.

#### Flag Semantics for `loom lock`, `loom fetch`, and `loom checkout`

- **`loom lock [--manifest <path>] [--artifact <name>] [--update]`:**
  - Without `--update`, preserves already-locked artifacts in `loom.lock` whose
    `recipe_digest` still matches `loom.toml` and resolves only added or
    modified entries.
  - `--update` forces re-fetching upstream sources and updating `loom.lock` for
    selected artifacts even when `recipe_digest` is unchanged.
  - `--artifact <name>` scopes resolution or `--update` to that single artifact
    and merges its updated entry into `loom.lock`, preserving all other locked
    artifacts verbatim.
- **`loom fetch [--manifest <path>] [--artifact <name>] [--frozen]`:**
  - Pre-populates `~/.loom/store` from `loom.lock` without writing a working
    tree and durably upserts `lockfile_roots`.
  - `--frozen` enforces Cargo-style lockfile strictness: refuses to proceed if
    `loom.lock` is missing or drifted from `loom.toml` (i.e., would require
    regenerating `loom.lock`).
- **`loom checkout [--manifest <path>] [--offline] [--frozen] [--verify] <ref>[:<subpath>] <target>`:**
  - Parses `<ref>[:<subpath>]` using RFC 0001's canonical grammar: explicit
    prefixes (`blake3:`, `b3:`, `pin:`, `lock:`) consume the prefix plus
    identifier/digest up to the **next** `:` (if any), with everything after
    that second `:` parsed as `<subpath>`; unprefixed inputs split on the first
    `:`. Both `ref:/subpath` and `ref:subpath` normalize identically.
  - **Fail-closed pin-vs-`loom.lock` disambiguation:** Explicit prefixes
    (`pin:<name>`, `lock:<name>`, `blake3:<hex>`, `b3:<hex>`, `snap_<ULID>`)
    resolve directly to their namespace. When `--manifest <path>` is passed,
    bare names resolve strictly against that lockfile. Otherwise, if a bare
    `<ref>` matches **both** an active Tier 1 pin (`pins.state = 'active'`)
    **and** an artifact in the current project's `loom.lock` pointing to
    *different* `tree_digest`s, `loom checkout` **fails closed** with a clear
    `miette` diagnostic instructing the user to pass `pin:<name>`,
    `lock:<name>`, or `--manifest <path>`—never silently shadowing one with the
    other.
  - When `<ref>` resolves through `loom.lock`, `loom checkout` verifies
    `recipe_digest` against `loom.toml` (honoring `--frozen`), durably upserts
    `lockfile_roots` when inserting or changing the mapping, and auto-fetches
    on cache miss unless `--offline` is supplied (in which case it fails closed
    and points the user toward `loom pin` for guaranteed offline availability).

| Command | Mutates Store? | Lock Mode | Purpose |
| --- | --- | --- | --- |
| `loom lock [--manifest <path>] [--artifact <name>] [--update]` | Yes (commits `remote_recipe` snapshots + `lockfile_roots`) | Exclusive during commit (+ opportunistic auto-GC) | Resolve `loom.toml`, validate `platforms` portability facts, write/merge `loom.lock`. |
| `loom fetch [--manifest <path>] [--artifact <name>] [--frozen]` | Yes (on miss + durable `lockfile_roots` upsert) | Shared on hit; exclusive on miss commit (+ opportunistic auto-GC) | Pre-populate `~/.loom/store` from `loom.lock` without writing a working tree. |
| `loom checkout [--manifest <path>] [--offline] [--frozen] [--verify] <ref>[:<subpath>] <target>` | On miss + durable `lockfile_roots` upsert + advisory `usage` | Shared during checkout; exclusive on miss (+ opportunistic auto-GC) | Materialize pin, snapshot/digest, or `loom.lock` artifact (or subtree) as independent files via RFC 0002 checkout. |
| `loom pin <ref> [--name <tag>]` | Yes (writes `snapshots/<id>.meta`) | Exclusive | Promote any local or remote snapshot into Tier 1 (never auto-evicted, `.meta`-backed). |
| `loom unpin <name\|id>` | Yes (rewrites or removes `snapshots/<id>.meta`) | Exclusive | Remove Tier 1 pin protection so `loom gc` may reclaim unique chunks (if not live in Tier 2). |
| `loom status` / `loom cache` | No | Shared | Display Tier 1 pins, Tier 2 live `loom.lock` workspaces, and Tier 3 cache with **logical/referenced** and **unique/reclaimable** bytes. |
| `loom gc [--dry-run] [--cache-budget <size>] [--prune-cache]` | No (`--dry-run`) / Yes | Shared (`--dry-run`) / Exclusive | Reconcile `.meta` leftovers, verify `lockfile_roots`, evict over-budget Tier 3 snapshots (GDSF, Band A before Band B), and sweep unreachable objects, `chunk_map_index`, and chunks. |
| `loom recover [--dry-run] [--op <uuid>] [--ack-manual <op-uuid>]` | Yes (completes/rolls back `journal/*.loom-journal`) | Shared (`--dry-run`) / Exclusive | Recover interrupted `loom sync` operations from `journal/*.loom-journal` (RFC 0003). |
| `loom catalog rebuild` | Yes (rebuilds `catalog.sqlite`) | Exclusive | Reconstruct `catalog.sqlite` (`objects`, indexes including `chunk_map_index`, `snapshots`, `snapshot_maps`, `pins`) from `snapshots/*.meta` and live `journal/*.loom-journal` (RFC 0002). |

### 8. Forward Seams (Explicitly Preserved, Out of Scope for v1)

This RFC intentionally stops at local + HTTPS/archive MAP workflows while
preserving two clean Phase 2/3 extension points:

1. **Phase 2 — Remote Chunk Store (R2 / S3):**
   Because `loom.lock` pins canonical RFC 0001 `tree_digest`s and the store
   separates canonical `Tree`/`ChunkMap` wire objects from local SQLite indexing,
   a Phase 2 remote backend exports individual raw chunks (`chunks/<blake3>`),
   individual `Tree` objects (`objects/tree/<tree_digest>`), and individual
   `ChunkMap` objects (`objects/map/<map_digest>`), publishing a small verified
   root + map-selection manifest **last** for atomic remote visibility.
   `catalog.sqlite` is **never** uploaded to a remote; it remains strictly a
   machine-local index. A future `loom.toml` source variant
   (`{ remote = "r2://...", tree = "blake3:..." }`) plugs directly into the same
   lockfile and cache-eviction model.
2. **Phase 3 — OCI / Docker Compatibility & Synthesizer:**
   An OCI image layer is *not* a flattened portable directory tree: it is an
   ordered tar changeset containing OCI whiteout markers (`.wh.<name>`,
   `.wh..wh..opq`) and full POSIX metadata (`uid`/`gid`, `mtime`, xattrs,
   devices), bound by two cryptographic byte-stream commitments—the compressed
   blob digest in the OCI manifest and the uncompressed tar stream `DiffID` in
   the image config. Flattening a tar stream into an RFC 0001 portable `Tree`
   cannot preserve original `DiffID` digests verbatim. Keeping acquisition
   decoupled from interpretation ensures Phase 3 can add an explicit OCI
   changeset profile (retaining tar framing/commitments when exact `docker pull`
   digest fidelity is required) or a Synthesizer that emits *newly minted* OCI
   images with new digests—without contaminating v1's portable `Tree` identity.

## Drawbacks

- **Temporary disk spooling for HTTPS ZIP archives.** Because ZIP's Central
  Directory lives at EOF, acquiring a remote `.zip` over HTTPS requires staging
  the compressed archive inside `~/.loom/store/v1/tmp/` (or `LOOM_TMPDIR` if
  redirected) before unpacking begins. Users pay temporary disk overhead equal
  to the compressed ZIP size (unlike streaming `.tar.zst` / `.tar.gz`, which
  requires zero archive spooling).
- **Two-file ceremony for declarative artifacts.** Managing `loom.toml` and
  `loom.lock` outside the store adds a locking step compared to ad-hoc
  `loom ingest` or shell download scripts, though that separation is precisely
  what guarantees deterministic wipe-and-rebuild reproducibility and clean
  Tier 2 lockfile liveness.
- **Fail-closed strictness on exotic archive features.** Rejecting device nodes,
  FIFOs, sockets, sparse/multi-volume tar headers, forward-referencing tar
  hardlinks, and escaping symlinks means some legacy rootful Linux tarballs
  cannot be ingested without upstream cleanup (even though standard backward
  internal tar hardlinks and `platforms = ["linux"]` sysroots are supported).
- **Loom-observed usage is an imperfect proxy for workspace activity in Tier 3.**
  Because independent checkouts are ordinary files
  (`ax:independence-over-aliasing`), Loom cannot observe compilers or IDEs
  reading a checked-out directory. While active projects stay protected in
  Tier 2 via `lockfile_roots` regardless of checkout activity, superseded
  Tier 3 entries are ranked solely by Loom-observed access frequency, cost, and
  recency. The worst-case consequence for remote caches is a cache miss and
  deterministic rebuild from `loom.lock`; unnamed local snapshots are only
  evicted after all remote Tier 3 caches are exhausted and print an explicit
  pin hint at creation time.
- **Stale `lockfile_roots` when repositories are moved.** Moving a repository on
  disk (`mv ~/repo ~/repo-v2`) turns the old `lockfile_roots` path stale during
  GC, dropping its artifacts from Tier 2 into Tier 3 until the next `loom fetch`
  or `loom checkout` in `~/repo-v2` re-registers the new path. Unlike
  `.loom-receipt` leases on durable local snapshots, this never causes data
  loss: Tier 1 pins are unaffected, and Tier 2 artifacts remain reconstructible
  from `loom.lock`.
- **Cache budgets measure store bytes, not CoW clone retention.** Evicting a
  Tier 3 cache entry removes its unique chunks from `~/.loom/store`, but on
  APFS, Btrfs, or ReFS, physical filesystem extents cloned into existing
  checked-out working trees remain allocated by the OS until those working trees
  are deleted or overwritten. Telemetry and dry-run output must therefore report
  *store bytes reclaimed*, never promising total volume free-space change.

## Rationale and Alternatives

### Why `lockfile_roots` Weak Pointers Beat `.loom-receipt` Checkout Leases

An earlier Loom prototype
([03-design-spec.md](../per/0000-initial-architecture-review/original-gemini-exploration/03-design-spec.md)
and
[04-action-plan.md](../per/0000-initial-architecture-review/original-gemini-exploration/04-action-plan.md))
modeled garbage collection around checkout leases: every `loom checkout` wrote a
hidden `.loom-receipt` file into the target directory and registered its
absolute path in the store database; `loom gc` then scanned registered paths and
pruned any artifact whose `.loom-receipt` had disappeared.

That design fails in three independent ways:

1. **Deleting a working directory is often the exact moment you need the
   artifact.** A developer runs `loom ingest ./build --name good-build` (or
   checks out a toolchain into `./tools/acme-cc`), deletes the working folder
   (`rm -rf`) to test a clean rebuild, and expects to restore it immediately
   from the store. Under checkout-lease GC, deleting the output folder destroys
   `.loom-receipt` and marks the backing artifact as garbage.
2. **Moving or renaming output directories silently breaks durable protection.**
   Running `mv ./project ./project-v2` leaves path-keyed checkout leases
   pointing at a nonexistent directory, threatening irreplaceable local
   snapshots.
3. **Workspace pollution violates `ax:independence-over-aliasing`.** Dropping
   hidden `.loom-receipt` files inside materialized directories dirties
   `git status`, alters directory hashes checked by build tools, and creates
   state users will inevitably delete when cleaning folders.

Loom's three-tier model resolves all three failure modes cleanly:

- **Tier 1 pins** (including named local snapshots) never depend on any external
  file path—deleting or moving a working directory never endangers them, and
  `snapshots/<id>.meta` survives even a complete `catalog.sqlite` wipe.
- **Tier 2 `lockfile_roots`** point only at existing, version-controlled
  `loom.lock` manifests that already live in the project root—writing **zero**
  hidden files into checked-out directories. Deleting `./tools/acme-cc` leaves
  `loom.lock` intact, so the toolchain stays live and re-materializes from cache
  in milliseconds. And if a repo is deleted or `loom.lock` upgrades to a newer
  release, stale `lockfile_roots` prune automatically and drop superseded trees
  cleanly into Tier 3.

### Why Three Tiers (With Default `20 GiB` Auto-GC) Instead of Two Tiers or Opt-In Budgets

A simpler two-tier design (`durable` vs. `reconstructible` with opt-in budgets)
exposes two real UX hazards:

1. **Unbounded growth by default vs. surprise eviction of active projects.**
   Shipping without a default cache cap lets `~/.loom/store` silently fill user
   SSDs; conversely, turning on auto-GC without Tier 2 `loom.lock` protection
   causes active repositories' dependencies to be evicted whenever another
   project fetches a large dataset. Protecting live `loom.lock` roots in Tier 2
   makes a built-in `20 GiB` default cap + opportunistic auto-GC safe out of the
   box.
2. **Unnamed scratch ingests vs. named local snapshots.** Treating every unnamed
   ad-hoc `loom ingest` as permanently non-evictable turns scratch snapshots
   into invisible permanent leaks, whereas silently evicting *named* snapshots
   violates user trust. Requiring explicit naming (`--name <tag>`) or
   `loom pin` for Tier 1—while evicting Tier 3 remote caches before unnamed
   local snapshots and printing a one-line pin hint on unnamed ingest—balances
   safety with bounded disk usage.

### Why Cost/Frequency-Aware Eviction (GDSF) Over Pure LRU

Pure LRU suffers from classic **scan pollution**: fetching a single one-off
`15 GiB` dataset or archive immediately pushes dozens of small, frequently used
compiler toolchains (`50–200 MiB` each) out of a `20 GiB` cache. Incorporating
decayed access frequency, acquisition cost, and unique store size (GDSF family)
keeps small hot toolchains resident while shedding large one-off artifacts
first, and ordering Band A (remote caches) strictly ahead of Band B (unnamed
local snapshots) protects local-only snapshots as long as reconstructible bytes
remain.

### Why Resolve Backward-Referencing TAR Internal Hardlinks

Rejecting all TAR `EntryType::Link` entries fail-closed is simpler to implement,
but breaks real-world upstream releases—most notably LLVM/Clang and Git
tarballs, which link aliases like `clang++ -> clang` or `git-receive-pack ->
git` via backward-referencing TAR hardlinks. Resolving valid backward
internal hardlinks into independent RFC 0001 `File` entries sharing the same
`file_digest` (while rejecting forward, external, or non-file targets and
counting logical bytes against bomb limits) makes real toolchains work out of
the box with full chunk deduplication and zero OS hardlink aliasing
(`ax:independence-over-aliasing`).

### Why Single Project-Level `loom.toml` + `loom.lock` in v1

Supporting Cargo-style multi-package workspaces or standalone `*.loom.toml`
files in v1 would complicate manifest discovery, lockfile merging, and
`lockfile_roots` tracking before the single-project workflow has been validated.
A single `loom.toml` (`[artifacts.<name>]`) paired with one sibling `loom.lock`
covers multi-artifact repositories cleanly and leaves a straightforward upward
path to workspaces once v1 ships.

### Why Declared `platforms` in `loom.toml` Instead of Unconditional Ingest Rejection

Rejecting Windows reserved names or case-folding collisions unconditionally on
every ingest would make it impossible to cache Linux OCI layers or Linux
cross-compilation sysroots on macOS or Windows laptops—even though
`~/.loom/store` stores chunks by BLAKE3 hex and trees inside SQLite. Conversely,
deferring all portability checks purely to checkout lets a Linux developer
unknowingly lock an archive that breaks Windows or macOS teammates hours later.
Bundler/Cargo-style `platforms` (defaulting to `["linux", "macos", "windows"]`)
plus recorded `[artifact.portability]` facts in `loom.lock` catches accidental
breakage immediately at `loom lock` time while letting `platforms = ["linux"]`
artifacts ingest cleanly on every host OS.

### Why `loom.toml` and `loom.lock` Belong Outside `~/.loom/store`

An alternative is storing recipes and lock metadata inside `catalog.sqlite`
under `~/.loom/store` (managed purely through imperative commands like
`loom add-remote <url>`). We reject that because:

- It destroys the wipe-and-rebuild guarantee: `rm -rf ~/.loom/store` would
  erase the very recipes and hashes required to reconstruct the store.
- It prevents committing pinned artifact descriptions alongside source code in
  Git, forcing teams to recreate imperative fetch scripts in CI anyway.

Keeping `loom.toml` and `loom.lock` in the project directory turns
`~/.loom/store` into a genuinely disposable cache for pinned external artifacts.

### Why Acquisition and Archive Interpretation Are Decoupled (and `LOOM_TMPDIR` for ZIP Spools)

An alternative is defining a single monolithic `Adapter` trait where each
source (`HttpsTarGzAdapter`, `LocalZipAdapter`, etc.) owns both transport and
parsing. Decoupling them avoids duplicating TLS, redirect policy, timeout
handling, download size caps, and BLAKE3/SHA-256 verification across every
format, and guarantees that a local `.tar.zst` archive goes through the exact
same trust-boundary gate as an HTTPS `.tar.zst` archive.

Similarly, choosing a push-based fallible visitor (`IngestSink`) with static
enum dispatch over `trait IngestSource { fn stream(&self) -> impl Iterator<...> }`
matches the true I/O requirements of both sequential streaming `tar` and
seekable Central-Directory `zip` without borrowing conflicts, heap-allocated
stream boxing, or premature buffering. Allowing `LOOM_TMPDIR` to redirect HTTPS
ZIP spools (with a default cap matching `max_compressed_bytes`) relieves pressure
on small home partitions without compromising RFC 0002's same-volume atomic
rename requirement for chunk staging.

### What Happens If We Do Nothing?

Without RFC 0004, Loom remains a local-only snapshotting engine whose store
grows without bound. Users cannot declaratively pin remote toolchains, catch
cross-platform filename hazards at lock time, or verify wipe-and-rebuild
determinism—and when `~/.loom/store` eventually fills their disk, their only
recourse is `rm -rf ~/.loom/store`, destroying their pinned local snapshots
along with everything else.

## Prior Art

- **Nix (`flake.nix` / `flake.lock`, fixed-output derivations, explicit GC roots):**
  Demonstrates keeping declarative lockfiles outside the store, verifying
  cryptographic source and output hashes, and driving GC from explicit roots
  (such as `gc-roots` symlinks) rather than ambient directory scans. Loom adapts
  this root model via `lockfile_roots` weak pointers and Tier 1 pins while
  remaining daemonless, rootless, and independent-file-first
  (`ax:portability-and-reality-first`) without `/nix/store` symlink farms.
- **Cargo (`Cargo.toml` / `Cargo.lock`) and Bundler (`Gemfile.lock` `PLATFORMS`):**
  Inform the unified CLI ergonomics (`lock` / `fetch` / `checkout`), two-file
  human-manifest / machine-lockfile workflow, sorted lockfile diffs, and
  explicitly declared target platform compatibility recorded in the lockfile.
- **Bazel (`http_archive`) and Git (`git gc`):**
  Inform explicit archive transforms (`strip_prefix`, `subpath`) and
  reachability-based garbage collection over content-addressed Merkle objects
  with strict reference-before-blob deletion ordering.
- **GDSF Web/Artifact Caching (Greedy-Dual-Size-Frequency):**
  Demonstrates why incorporating size, acquisition cost, and decayed frequency
  outperforms pure LRU on heterogeneous artifact sizes by resisting one-off
  large-object scan pollution.
- **OCI Image Specification (`DiffID` vs. layer digest, `.wh.` whiteouts):**
  Clarifies why container layers are tar changesets with dual byte-stream
  commitments rather than portable directory trees, preventing premature
  over-promising on Phase 3 compatibility.

## Unresolved Questions

All load-bearing Stage 1 design choices for RFC 0004 are settled above. The
remaining open items are scoped to Stage 2 implementation detail and Stage 3
real-use observation:

### Implementation Details to Settle During Stage 2

- Exact SQLite DDL, indexes, and composite `(kind, digest)` foreign-key
  constraints for `lockfile_roots` and `usage` (extending RFC 0002's unified
  `snapshots` / `snapshot_maps` / `pins` schema) plus advisory `usage` batching
  thresholds.
- Exact default ceilings for decompression bomb protection
  (`max_compressed_bytes`, `max_uncompressed_bytes`, `max_expansion_ratio`,
  `max_entries`) and the CLI / `~/.loom/config.toml` override syntax.
- Synchronous HTTP retry/backoff policy in `ureq`, proxy handling
  (`HTTPS_PROXY` / `NO_PROXY`), and non-secret authentication hooks (e.g.,
  reading bearer tokens from environment variables or `.netrc`—stripped on
  cross-origin redirects—without ever writing credentials into `loom.toml` or
  `loom.lock`).

### Questions Requiring Real-Use Observation in Stage 3

- **Cost/frequency eviction weights:** Empirical tuning of the GDSF decay
  half-life, `size_floor`, and acquisition-cost weighting across mixed developer
  and CI workloads (small hot toolchains vs. large one-off datasets).
- **Opportunistic auto-GC hysteresis and tail latency:** Observing whether the
  `1.10 × budget` high-water / `0.90 × budget` low-water hysteresis and in-DB
  Tier 3 `snapshots.logical_bytes` pre-check keep opportunistic auto-GC pauses
  imperceptible at the end of cache-populating mutators under shared CI and
  multi-repo developer workloads.
- **Tentative CLI verb ergonomics:** Dogfooding validation of the unified
  Cargo-style CLI vocabulary (`loom checkout` with explicit `pin:` / `lock:`
  disambiguation, `loom pin` / `loom unpin`, `loom lock` / `loom fetch`,
  `loom status` / `loom cache`, `loom recover`, and `loom catalog rebuild`).

## Future Possibilities

- **Multi-Package Workspaces and Standalone Recipe Files:** Extending v1's
  single project-level `loom.toml` + `loom.lock` to support Cargo-style
  workspace roots sharing a single `loom.lock` across member manifests, or
  standalone single-artifact recipe files (`toolchain.loom.toml`).
- **Phase 2 Remote Chunk Registries (R2 / S3):** Pushing and pulling raw chunks
  plus individual canonical `Tree` and `ChunkMap` records with commit-last
  manifest publication, enabling team-wide deduplicated cache sharing without
  ever uploading `catalog.sqlite`.
- **Phase 3 OCI Image Adapter & Synthesizer:** Supporting OCI layer changesets
  (whiteouts, POSIX metadata, compressed-blob and `DiffID` commitments) as a
  dedicated profile alongside v1 portable trees, plus on-the-fly OCI tarball
  synthesis for legacy container clients.
- **Additional Codecs and Upstream Signatures:** Adding `xz`/`lzma` or `bzip2`
  decompressors under the same bomb-bounded streaming interface, and optional
  signature verification hooks (minisign, Sigstore/cosign, OpenPGP) executed
  during `loom lock`.


