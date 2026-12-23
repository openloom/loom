---
stage: proposal
axioms:
  - ax:logical-identity-over-physical-layout
  - ax:explicit-durability-boundaries
requires:
  - 0001 >= accepted
  - 0002 >= accepted
---

# RFC 0004: Declarative Recipes, Archive Adapters, and Retention GC

## Summary

This RFC defines Loom's declarative artifact layer—human-authored `loom.toml`
recipes and machine-generated `loom.lock` lockfiles stored outside
`~/.loom/store`—together with a decoupled byte-acquisition and archive-unpacking
adapter pipeline (`HTTPS`, local files, `raw`, `tar`+`gzip`/`zstd`, and `zip`)
and a two-tier durability and usage-based garbage collector (`loom gc`,
`loom forget` / `loom rm`). Together, these mechanisms let users declaratively
acquire remote or archived artifacts, wipe and deterministically rebuild
`~/.loom/store` to the exact same RFC 0001 `Tree` digest, and automatically
evict reconstructible caches under a size budget without ever silently deleting
durable local snapshots or the shared chunks they depend on.

## Motivation

Loom's promise is simple: *describe an artifact once, materialize exactly the
files you need anywhere as ordinary independent files, and deduplicate bytes
across versions and projects.* RFC 0001 establishes how Loom identifies an
artifact (canonical per-directory Merkle `Tree` objects decoupled from physical
`ChunkMap`s), RFC 0002 defines the local chunk store and safe CoW-or-streaming
materialization, and RFC 0003 specifies crash-recoverable in-place `loom sync`.

What those three RFCs deliberately leave open are the two lifecycle edges that
make a content-addressed store practical over months of real work:

1. **Declarative acquisition and wipe-and-rebuild reproducibility.** Teams need
   to pin external toolchains, SDK tarballs, prebuilt binaries, and datasets in
   source control so every developer laptop and CI runner materializes the exact
   same tree—even after deleting `~/.loom/store` completely. Running `curl | tar`
   in a shell script loses deduplication across consecutive versions, invites
   archive-extraction vulnerabilities, and has no canonical content identity.
2. **Bounded local disk usage without silent data loss.** A local chunk store
   without garbage collection grows monotonically until it fills the user's SSD.
   Yet a naive LRU cache over everything in `~/.loom/store` would be
   catastrophic: a pinned remote toolchain can always be rebuilt from its
   lockfile, whereas a local directory snapshot created by `loom ingest` or
   `loom sync` may exist *nowhere else*.

Earlier Loom sketches attempted to solve garbage collection by tracking
checked-out working directories as "leases" backed by hidden `.loom-receipt`
files. That approach breaks down under everyday developer behavior: deleting a
working tree is often the exact moment you expect to restore it from the store,
and moving a folder invalidates path-keyed leases silently.

The only sound resolution is to separate **reconstructible caches** from
**durable local state** as a first-class architectural boundary
(`ax:explicit-durability-boundaries`), keep declarative recipes and lockfiles
outside the store so the cache can be wiped without losing intent, and keep
logical artifact identity strictly independent of local chunking layout
(`ax:logical-identity-over-physical-layout`).

## Guide-Level Explanation

### End-to-End Walkthrough

Consider a developer maintaining a repository that depends on two consecutive
releases of a native compiler toolchain (`acme-cc` `1.4.0` and `1.4.1`,
distributed as `.tar.zst` archives over HTTPS). Both releases live in a
project-level `loom.toml` checked into Git alongside the codebase:

```toml
# loom.toml
schema = 1

[artifacts.toolchain-1_4_0]
source = { url = "https://releases.example.com/acme-cc/acme-cc-1.4.0-aarch64-darwin.tar.zst" }
transforms = [
  { op = "unzstd" },
  { op = "untar" },
  { op = "strip_prefix", prefix = "acme-cc-1.4.0" },
]

[artifacts.toolchain-1_4_1]
source = { url = "https://releases.example.com/acme-cc/acme-cc-1.4.1-aarch64-darwin.tar.zst" }
transforms = [
  { op = "unzstd" },
  { op = "untar" },
  { op = "strip_prefix", prefix = "acme-cc-1.4.1" },
]
```

First, the developer resolves and locks both recipes. Loom streams each archive
over HTTPS, verifies archive trust boundaries while chunking on the fly, commits
canonical `Tree` and `ChunkMap` objects into `~/.loom/store/v1/`, and writes
`loom.lock` next to `loom.toml`:

```console
$ loom lock
Locking 2 artifacts from loom.toml...
  toolchain-1_4_0  downloaded 68.4 MiB -> 184.2 MiB logical (184.2 MiB new,   0.0 MiB reused)
                   tree: blake3:7c9e2a41...d018
  toolchain-1_4_1  downloaded 69.1 MiB -> 186.0 MiB logical ( 31.6 MiB new, 154.4 MiB reused [83.0%])
                   tree: blake3:4b10f8c3...9a72
Wrote loom.lock (schema v1). Both entries cached as reconstructible.
```

Because `1.4.0` and `1.4.1` share most of their runtime libraries and headers,
FastCDC deduplicates 83% of the second release's bytes automatically. The
developer can now materialize either toolchain—or just its `bin/` subtree—into
any working path as ordinary, mutable, independent files:

```console
$ loom realize toolchain-1_4_1 ./tools/acme-cc
Realized toolchain-1_4_1 (blake3:4b10f8c3...9a72) -> ./tools/acme-cc
  412 files (186.0 MiB) | 389 single-chunk cloned (CoW), 23 multi-chunk streamed | 0.19s
```

Now prove that `~/.loom/store` is genuinely a reconstructible cache for pinned
recipes. Wipe the store completely and re-realize from `loom.lock`:

```console
$ rm -rf ~/.loom/store
$ loom realize toolchain-1_4_1 ./tools/acme-cc-rebuilt
Cache miss for toolchain-1_4_1; acquiring pinned source from loom.lock...
  verified source blake3:91af0c... (69.1 MiB)
  verified tree   blake3:4b10f8c3...9a72 (exact match)
Realized toolchain-1_4_1 (blake3:4b10f8c3...9a72) -> ./tools/acme-cc-rebuilt
  412 files (186.0 MiB) | 389 single-chunk cloned (CoW), 23 multi-chunk streamed | 1.84s
```

The rebuilt tree digest is bit-for-bit identical to the digest pinned in
`loom.lock`, even if a future version of Loom changed its local FastCDC profile.

Next, suppose the developer also snapshots a local build directory containing
irreplaceable experimental outputs alongside copied toolchain binaries—creating
chunks shared between the local snapshot and the cached toolchains:

```console
$ loom fetch toolchain-1_4_0
$ loom ingest ./scratch-build --name exp-baseline
Committed durable snapshot snap_01J9X4K8... (tag: exp-baseline)
  tree: blake3:e52d9104...6f11 | 94.0 MiB logical (18.5 MiB new, 75.5 MiB reused)
```

Later, the developer inspects garbage collection under a 120 MiB cache budget:

```console
$ loom gc --dry-run --cache-budget 120MiB
Store inventory (~/.loom/store/v1):
  Durable roots (protected): 1 snapshot (exp-baseline, 94.0 MiB logical)
  Reconstructible cache:     2 entries  (140.3 MiB cache-only chunks; budget: 120.0 MiB)

GC plan (dry-run, no changes made):
  Evict cache entry: toolchain-1_4_0 (blake3:7c9e2a41...d018, last used 14m ago)
    reclaimable chunks: 64 files (29.8 MiB)
    shared chunks kept: 318 files (154.4 MiB still referenced by exp-baseline, toolchain-1_4_1)
  Keep  cache entry: toolchain-1_4_1 (blake3:4b10f8c3...9a72, last used 2m ago; 110.5 MiB cache-only)
  Protect durable:   exp-baseline (snap_01J9X4K8..., never budget-evicted)

Summary: would reclaim 29.8 MiB across 64 chunks and 19 metadata objects.
```

`toolchain-1_4_0` is evicted because it is reconstructible from `loom.lock` and
exceeds the cache budget. Every chunk it shares with `exp-baseline` or
`toolchain-1_4_1` survives untouched. `exp-baseline` is never touched by cache
pressure; reclaiming it requires an explicit user decision:

```console
$ loom forget exp-baseline
Removed durable root 'exp-baseline' (snap_01J9X4K8...).
Run `loom gc` to reclaim unreferenced chunks.
```

### The Four-Part Mental Model

1. **Recipes and locks live outside `~/.loom/store`.**
   `loom.toml` expresses *intent* (where to fetch bytes and how to unpack or
   project them). `loom.lock` expresses *verified commitment* (exact source size
   and cryptographic digest, adapter/transform versions, and the resulting RFC
   0001 `tree_digest`). Because both files live in your repository—never inside
   the evictable store—wiping `~/.loom/store` never destroys the ability to
   reconstruct a pinned artifact.

2. **Logical identity never leaks local chunking.**
   In accordance with `ax:logical-identity-over-physical-layout`, `loom.lock`
   pins only the source byte digest and the output `tree_digest`. It omits
   FastCDC `profile_id`s, `ChunkMap` hashes, timestamps, and store paths. Two
   machines using different chunking strategies still agree on every byte of
   `loom.lock`.

3. **Byte acquisition and format interpretation are decoupled.**
   Fetching bytes from an HTTPS URL or local file is a pure transport concern
   that verifies size and cryptographic hash. Interpreting those bytes (`raw`,
   `gunzip`/`unzstd`, `untar`, `unzip`, `strip_prefix`, `subpath`) is a pure
   format concern that feeds a single fail-closed ingest pipeline. Every archive
   passes the exact same security checks before a single `Tree` is committed.

4. **Durability is an explicit store property, not a checkout heuristic.**
   Loom divides store roots into two explicit tiers:
   - **Reconstructible Cache:** entries derived from `loom.toml` + `loom.lock`.
     Tracked by Loom-observed operation recency and safely evictable under an
     LRU size budget.
   - **Durable Local State:** snapshots created by `loom ingest` or `loom sync`,
     plus explicitly created tags. Protected by `snapshots/<id>.meta` on disk
     (RFC 0002) and never silently evicted by cache quotas.

   Because materialized checkouts are independent working trees
   (`ax:independence-over-aliasing`), Loom does not drop `.loom-receipt` files
   into workspaces and does not pretend to observe ordinary OS filesystem reads
   made by compilers or editors. Recency reflects actual Loom operations
   (`realize`, `checkout`, `fetch`), recorded in batched SQLite updates after
   reads.

## Reference-Level Explanation

### 1. Declarative Recipe Format (`loom.toml`)

`loom.toml` is a UTF-8 TOML 1.0 document (parsed with the `toml` crate, `1.2.3`).
It declares one or more named artifacts using a closed, statically validated
schema:

```toml
schema = 1

[artifacts.<name>]
source = { url = "https://..." }   # or { path = "./relative/file.tar.zst" }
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
- **Artifact `<name>`:** ASCII identifier matching `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`.
  Must not contain `:`, `/`, `\`, or whitespace so `<name>[:<subpath>]` parses
  unambiguously on the CLI.
- **`source` (required inline table):** Exactly one source variant:
  - `{ url = "<https-url>", sha256 = "<optional-64-hex>" }`: HTTPS URL. Plain
    `http://` URLs are rejected by default to prevent silent downgrade or
    in-transit tampering before lock time. An optional `sha256` field lets
    authors transcribe an upstream release checksum directly into `loom.toml`;
    `loom lock` verifies it during resolution.
  - `{ path = "<relative-utf8-path>" }`: Local archive or raw file resolved
    relative to the directory containing `loom.toml`. Useful for air-gapped
    builds or vendored upstream archives.
- **`transforms` (required array of tables):** An ordered, normalized pipeline
  transforming the acquired byte stream into a canonical RFC 0001 `Tree`. Every
  transform belongs to one of three phases, which must appear in strict phase
  order (`decompress* -> unpack -> tree*`):

| Phase | `op` | Parameters | Semantics |
| --- | --- | --- | --- |
| Decompress | `gunzip` | *(none)* | Streams through RFC 1952 `gzip` decoder (`flate2`). |
| Decompress | `unzstd` | *(none)* | Streams through RFC 8878 `zstd` decoder (`zstd`). |
| Unpack (exactly one) | `raw` | `filename: String` (required valid single RFC 0001 file name), `executable: bool` (default `false`) | Emits a root `Tree` containing one `File` entry with `filename` and `executable`. |
| Unpack (exactly one) | `untar` | *(none)* | Decodes POSIX ustar / PAX / GNU tar stream (`tar`) into canonical entries. |
| Unpack (exactly one) | `unzip` | *(none)* | Decodes ZIP archive (`zip`) via validated Central Directory. |
| Tree | `strip_prefix` | `prefix: String` (normalized relative path, no leading/trailing `/`, no `.` or `..`) | Removes leading `<prefix>/` from every entry path. If a directory entry equals `<prefix>`, it becomes the virtual root. Fails closed if any entry does not match `<prefix>` (preventing silent file drops or unintended root leaks). |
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
deterministic byte sequence (source kind, canonical URL/path, optional declared
`sha256`, and ordered normalized transform descriptors with defaults populated)
and hashes it with BLAKE3 to produce `recipe_digest`.

### 2. Lockfile Format (`loom.lock`)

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

[artifact.source]
kind = "https"
url = "https://releases.example.com/acme-cc/acme-cc-1.4.0-aarch64-darwin.tar.zst"
size = 71722598
blake3 = "e3a71d0b..."
sha256 = "8f434346..."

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
```

#### Lockfile Contracts

1. **Source commitment:** `source.size` (`u64`) and `source.blake3` (64
   lowercase hex chars) are mandatory. `source.sha256` (64 lowercase hex chars)
   is always computed and recorded during streaming acquisition for external
   auditability and parity with upstream checksum files.
2. **Adapter and transform versioning:** `pipeline.adapter_version` and each
   step's `version` pin the exact interpretation semantics (path validation,
   symlink normalization, tar/zip parser rules, transform behavior). If a future
   Loom release changes an adapter's canonical output semantics, it bumps the
   version number rather than silently producing a different `tree_digest` for
   existing lockfiles.
3. **Output commitment:** `output.wire_version` pins RFC 0001's `LOOM` framing
   version (`1`), and `output.tree_digest` pins the exact root `Tree` digest
   (`kind = 1`).
4. **Explicitly excluded fields (`ax:logical-identity-over-physical-layout`):**
   `loom.lock` MUST NOT record `profile_id`, `ChunkMap` digests, chunk lists,
   local store paths, wall-clock timestamps, or host metadata. Rechunking local
   storage never invalidates `loom.lock`.
5. **Drift detection:** Commands that consume `loom.lock` (`loom fetch`,
   `loom realize`) recompute `recipe_digest` from `loom.toml` and verify it
   matches `artifact.recipe_digest`. If `loom.toml` changed without re-running
   `loom lock`, Loom fails closed with a diagnostic instructing the user to run
   `loom lock` (or `--frozen` in CI to enforce lockfile cleanliness).

#### Deterministic Rebuild Invariant

On a cold store (including immediately after `rm -rf ~/.loom/store`):

1. Read `loom.toml` and `loom.lock`; verify `recipe_digest` matches.
2. Check `~/.loom/store/v1/catalog.sqlite` for `output.tree_digest` with a
   complete, verified `ChunkMap` closure. If present, reuse the cached tree
   directly (no network I/O).
3. On cache miss, acquire the source bytes, checking `size`, `blake3`, and
   `sha256` (if recorded).
4. Execute the exact locked `pipeline.steps` through the archive trust-boundary
   gate into the ingest sink, producing `computed_tree_digest`.
5. Assert `computed_tree_digest == lock.output.tree_digest` **before**
   committing the `recipe_cache` entry or touching any materialization target.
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
verified seekable handle) with bounded resource consumption:

```rust
pub struct SourceDigest {
    pub size: u64,
    pub blake3: [u8; 32],
    pub sha256: [u8; 32],
}

/// Strict ceilings enforced incrementally while streaming.
pub struct AcquisitionLimits {
    pub max_compressed_bytes: u64,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    pub max_redirects: u32,
}
```

- **`LocalFileSource`:** Opens a regular file (rejecting FIFOs, sockets, and
  directories), wraps reads in `HashingReader` (computing streaming BLAKE3 and
  SHA-256 simultaneously without `mmap`, consistent with RFC 0002's `SIGBUS`
  avoidance), and enforces `max_compressed_bytes`.
- **`HttpsSource`:** Uses synchronous streaming HTTP/HTTPS via `ureq` (`3.6`),
  keeping Loom daemonless and free of an async runtime in MAP. Enforces HTTPS
  scheme, system/webpki TLS verification, bounded redirects (rejecting
  HTTPS-to-HTTP downgrades), connect/read timeouts, and `max_compressed_bytes`.
  If the server supplies `Content-Length` exceeding `max_compressed_bytes` (or
  disagreeing with a locked `source.size`), Loom aborts before downloading the
  body; however, the *streamed* byte count and cryptographic hashes remain the
  sole authoritative check.

#### Stage B: Format Interpretation & Fallible Visitor (`IngestSink`)

Instead of returning iterators of entry readers, format decoders accept a
mutable reference to a fallible visitor (`IngestSink`) via static dispatch:

```rust
pub trait IngestSink {
    fn visit_dir(&mut self, path: &CanonicalRelPath) -> Result<(), IngestError>;

    fn visit_file<R: std::io::Read>(
        &mut self,
        path: &CanonicalRelPath,
        executable: bool,
        size_hint: Option<u64>,
        reader: &mut R,
    ) -> Result<(), IngestError>;

    fn visit_symlink(
        &mut self,
        path: &CanonicalRelPath,
        target: &str,
    ) -> Result<(), IngestError>;
}
```

A closed enum (`ArchiveFormat::{Raw, Tar, Zip}` and
`Compression::{None, Gzip, Zstd}`) dispatches statically at the top of the
pipeline—no trait objects are required for adapters. Each format handles I/O
according to its physical geometry:

- **`raw` (optional `gunzip`/`unzstd`):** Wraps `HashingReader` in a bounded
  decompressor (if configured) and calls `sink.visit_file(...)` once. Memory
  usage is $O(\text{max\_chunk\_size})$ (~2 MiB).
- **`tar` (optional `gunzip`/`unzstd`):** Purely sequential single-pass
  streaming using `tar` (`0.4.47`) over `flate2` (`1.1`) or `zstd` (`0.14`).
  Each entry reader is wrapped in a bomb-accounting reader and streamed straight
  into `sink.visit_file`, which runs FastCDC v2020 and writes loose chunks via
  `BlobStore::put_if_absent` (RFC 0002) on the fly. No temporary extraction
  directory is created.
- **`zip` (`zip` `9.10`):** A ZIP archive's authoritative table of contents (the
  Central Directory and End of Central Directory record) lives at the *end* of
  the file; local file headers may omit lengths (data descriptors) or disagree
  with the Central Directory in crafted archives. Streaming ZIP sequentially
  from local headers is therefore unsafe and explicitly forbidden.
  - For `LocalFileSource`, Loom hashes the file sequentially to verify
    `SourceDigest` (with pre-lock identity or stat-stability check), then seeks
    to `0` and opens `zip::ZipArchive` directly on the file handle.
  - For `HttpsSource`, Loom streams the HTTP body through `HashingReader` into a
    bounded temporary spool file inside `~/.loom/store/v1/tmp/` (created via
    `tempfile` `3.27.0`, automatically unlinked on drop or swept by GC on crash),
    capped by `max_spool_bytes <= max_compressed_bytes`. Once EOF is reached,
    Loom verifies exact `source.size` and `source.blake3` (for locked fetches),
    opens `ZipArchive` over the verified spool file, and pushes every
    Central-Directory entry through `IngestSink`.

#### Stage C: Staged Commit Semantics

As `IngestSink` receives entries, it validates every trust boundary, applies
`strip_prefix` / `subpath`, streams regular file payloads into loose chunks via
`BlobStore::put_if_absent` (RFC 0002), and builds an in-memory canonical
directory graph and `ChunkMap` table.

Because loose chunks are immutable and content-addressed, writing chunks during
streaming cannot corrupt any existing store state if the archive later fails a
trust check or hash mismatch at the final byte; any orphaned chunks are cleanly
reclaimed by `loom gc`. Only after:

1. the entire archive stream reaches clean EOF (verifying trailing tar/gzip/zstd
   checksums and rejecting trailing unconsumed garbage beyond locked `size`),
2. `SourceDigest` matches `loom.lock` (when locked),
3. every path, symlink, duplicate, entry-type, and expansion invariant holds, and
4. `computed_tree_digest` matches `loom.lock` (when locked),

does Loom serialize all `Tree` and `ChunkMap` objects in RFC 0001 binary wire
format and commit them in a single SQLite transaction (`synchronous=FULL`)
alongside the `recipe_cache` entry and its pinned `ChunkMap` selections.

### 4. Archive Trust Boundaries (Fail-Closed)

Remote archives are untrusted input. Every rule below is enforced **before**
committing any `Tree` object to the catalog or writing to any target directory:

1. **Path canonicalization & traversal rejection:**
   - Reject non-UTF-8 paths (v1 portable profile per RFC 0001), empty paths, NUL
     bytes, and backslashes (`\`).
   - Reject absolute paths (leading `/` or Windows drive prefixes such as `C:`
     or UNC prefixes).
   - Reject `.` or `..` components anywhere in raw archive paths (except a
     benign leading `./` wrapper normalized *before* `strip_prefix`—rejecting
     internal `./` or any `..` component unconditionally).
   - Reject Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`,
     `COM1`–`COM9`, `LPT1`–`LPT9`, case-insensitively with or without
     extensions) and components ending in ASCII space or `.`, matching RFC
     0001/0002 portable projection safety.
   - Enforce `max_path_bytes` (default `4096`) and `max_path_depth` (default
     `128`).
2. **Duplicate, conflicting, and collision rejection:**
   - Reject duplicate file or symlink paths (never allow a later archive entry
     to silently overwrite an earlier one).
   - Reject path/directory conflicts (e.g., regular file `a/b` alongside file
     `a/b/c`).
   - Reject case-folding collisions (ASCII and Unicode simple case-folding) and
     Unicode `NFC`/`NFD` normalization collisions within the same parent
     directory so an archive ingested on Linux cannot break checkout on macOS
     APFS or Windows NTFS/ReFS.
3. **Symlink escape validation:**
   - Reject absolute symlink targets (starting with `/`, `\`, or drive letter).
   - Resolve each relative symlink target lexically against its parent directory
     within the **post-transform** (`strip_prefix` / `subpath`) root. If the
     running directory depth ever drops below `0` at any intermediate step
     (e.g., `a/../../a/file` escapes the root even though it lands back inside),
     reject the archive.
   - Reject symlink chains whose target contains NUL bytes or exceeds
     `max_path_bytes`.
4. **Entry type & metadata normalization:**
   - Permit only regular files (normalized to RFC 0001's `executable: bool`,
     true iff `(mode & 0o111) != 0`), directories, and symlinks.
   - Reject FIFOs, character devices, block devices, Unix domain sockets,
     GNU/PAX sparse headers, GNU multi-volume headers, and encrypted ZIP
     entries.
   - Reject TAR internal hardlinks (`EntryType::Link`) in the baseline fail-closed
     rule (see *Unresolved Questions* on whether backward-referencing tar
     hardlinks should optionally materialize as duplicate independent files).
   - Discard `uid`/`gid`, `mtime`, ACLs, and xattrs during portable `Tree`
     construction (`ax:logical-identity-over-physical-layout`).
5. **Decompression & expansion bomb limits:**
   Every byte produced by a decompressor or archive entry updates monotonic
   counters checked on every read buffer:
   - `max_compressed_bytes`: cap on acquired source bytes (default `4 GiB`).
   - `max_uncompressed_bytes`: cap on total uncompressed payload bytes across
     the entire archive (default `16 GiB`).
   - `max_expansion_ratio`: cap on `uncompressed_bytes / max(compressed_bytes,
     16 MiB)` (default `100.0`). The `16 MiB` floor prevents false positives on
     tiny, highly compressible archives (e.g., a 10 KiB tarball of text).
   - `max_entries`: cap on total entries including directories and symlinks
     (default `500_000`).
   - Exceeding any ceiling aborts decoding immediately—before reading the rest
     of the stream—and returns a structured `miette` diagnostic showing the
     triggered limit and how to raise it explicitly if a legitimate giant
     archive requires it.

### 5. Two-Tier Durability Model and Catalog Extensions

RFC 0002 introduces `~/.loom/store/v1/catalog.sqlite` (`rusqlite` `0.44.0`
bundled, WAL mode, `synchronous=FULL`, `foreign_keys=ON`, `busy_timeout`)
alongside checksummed `snapshots/<id>.meta` rebuild exports. RFC 0004 extends
the catalog with explicit durability separation without weakening RFC 0002's
rebuildability invariant:

| Tier | Created By | Authoritative Source of Truth | On-Disk `.meta` Backup | Eligible for Budget Auto-Eviction? | Removal Mechanism |
| --- | --- | --- | --- | --- | --- |
| **Durable Local State** | `loom ingest`, `loom sync`, `loom tag` | `~/.loom/store/v1/` (`snapshots/<id>.meta` + chunks) | Yes (required before commit) | **Never** | Explicit `loom forget` / `loom rm`, then `loom gc` |
| **Reconstructible Cache** | `loom lock`, `loom fetch`, `loom realize` | External `loom.toml` + `loom.lock` | No (rebuildable from `loom.lock`) | **Yes** (LRU under budget) | Auto-collection or `loom gc [--prune-cache]` |

#### Logical Catalog Tables Added by RFC 0004

Building on RFC 0002's `objects(kind, digest, bytes)`, `tree_edges`,
`map_chunks`, `snapshots`, and `tags` tables:

- **`recipe_cache`:**
  - `cache_id` (primary key)
  - `recipe_digest` (32-byte BLAKE3)
  - `source_blake3` (32-byte BLAKE3)
  - `tree_digest` (32-byte BLAKE3, FK to `objects`)
  - `logical_bytes` (`u64`)
  - `created_at` (Unix epoch seconds)
  - `last_used_at` (Unix epoch seconds)
  - `use_count` (`u64`)
- **`recipe_cache_maps`:**
  - `(cache_id, map_digest)` — pins the exact RFC 0001 `ChunkMap` digests
    selected for each file in this cached `Tree`, matching how durable
    `snapshots` pin their `map_digest`s in RFC 0002.

If `catalog.sqlite` is ever wiped and rebuilt from `snapshots/*.meta` (RFC
0002), every durable snapshot and its pinned `ChunkMap`s are restored intact;
reconstructible `recipe_cache` rows are simply absent until the next `loom fetch`
or `loom realize` rebuilds them from `loom.lock`.

#### Promotion Between Tiers

If a user explicitly creates a named tag pointing to a recipe-cached
`tree_digest` (`loom tag <tree_digest> pinned-toolchain`), or runs `loom ingest`
on a directory whose canonical `Tree` happens to match a cached `tree_digest`,
that `tree_digest` gains a durable root in `tags` or `snapshots`. Subsequent
cache eviction may remove the `recipe_cache` row, but every `Tree`, pinned
`ChunkMap`, and chunk reachable from the durable root remains protected.

#### Honest, Batched Usage Recency Accounting

Loom updates `recipe_cache.last_used_at` and `use_count` when Loom itself reads
a cached artifact (`loom realize`, `loom checkout`, `loom fetch` cache hit,
`loom inspect`). To preserve fast, concurrent read materialization:

- Read commands hold RFC 0002's **shared** OS `flock` through materialization.
- Recency touches are buffered in memory per invocation and flushed in a single
  short SQLite WAL write transaction (`busy_timeout` bounded, e.g., 50 ms)
  *after* materialization succeeds.
- If the store is mounted read-only or SQLite reports `SQLITE_BUSY` because a
  mutator holds the write lock, the recency update is skipped silently with a
  debug trace—a missed LRU touch must never fail a read-only checkout.
- Loom **never** writes `.loom-receipt` files into checked-out directories and
  **never** scans external workspaces during GC.

### 6. GC Reachability Graph, Eviction Policy, and Concurrency

#### Complete Reachability Graph

Garbage collection computes the live root set $R$ as the union of four explicit
root sources:

$$R = R_{\text{durable\_snapshots}} \cup R_{\text{tags}} \cup R_{\text{in\_flight\_ops}} \cup R_{\text{within\_budget\_cache}}$$

1. **$R_{\text{durable\_snapshots}}$:** Every active row in `snapshots`, cross-verified
   against `~/.loom/store/v1/snapshots/<id>.meta` (if an unindexed `.meta` file
   exists on disk after an interrupted crash, GC fails closed and instructs the
   user to run catalog recovery rather than deleting chunks referenced by that
   `.meta` file).
2. **$R_{\text{tags}}$:** Every entry in `tags` (with its pinned `ChunkMap`
   set).
3. **$R_{\text{in\_flight\_ops}}$:** Any active recovery journal in
   `~/.loom/store/v1/journal/` (RFC 0003), ensuring an interrupted `loom sync`
   whose backup or staged directory is still pending recovery can never lose its
   backing snapshot chunks.
4. **$R_{\text{within\_budget\_cache}}$:** The subset of `recipe_cache` entries
   retained by the LRU budget policy below.

From every root $r \in R$, GC traverses the complete RFC 0001 / RFC 0002 object
graph using SQLite recursive CTEs over `tree_edges` and `map_chunks`:

```text
root (durable_snapshot | tag | in_flight_op | within_budget_cache)
  │
  ├──► root Tree (kind = 1)
  │      └──► recursive child Directory Trees (kind = 1)
  │             └──► File entries (file_digest)
  │
  └──► pinned ChunkMap selections (map_digest, kind = 2)
         └──► ordered chunks (chunk_digest) -> chunks/xx/<blake3>
```

Pinning exact `map_digest` selections per root guarantees deterministic
reachability even when multiple chunking profiles coexist in the store for the
same `file_digest`: an old `ChunkMap` (and any chunks unique to it) becomes
collectible as soon as no live root pins that `map_digest`.

#### Shared-Chunk Preservation Proof

Let $C(r)$ denote the set of chunk digests reachable from root $r$. Let
$D = R_{\text{durable\_snapshots}} \cup R_{\text{tags}} \cup R_{\text{in\_flight\_ops}}$
be the non-evictable root set, and let $K = R_{\text{within\_budget\_cache}}$ be
the retained cache entries. GC computes the deletion candidate set solely as:

$$\text{SweepChunks} = \text{StoredChunks} \setminus \left(\bigcup_{r \in D} C(r) \;\cup\; \bigcup_{k \in K} C(k)\right)$$

For any evicted cache entry $e \notin K$ and any chunk $c \in C(e)$ that is also
referenced by any durable snapshot $d \in D$ (or any retained cache entry
$k \in K$), $c \in C(d) \subseteq \bigcup_{r \in D \cup K} C(r)$, therefore
$c \notin \text{SweepChunks}$. Evicting $e$ can *only* reclaim chunks whose
sole live references were evicted cache entries or already-unpinned orphans.

#### Budget Accounting and Greedy LRU Eviction

Cache budgets govern **cache-only store bytes**—the physical byte sum of chunks
(and metadata objects) reachable from `recipe_cache` that are *not* already
pinned by any non-evictable root in $D$:

1. Compute the protected chunk set $P = \bigcup_{r \in D} C(r)$.
2. Compute the current cache-only chunk set
   $U = \left(\bigcup_{e \in \text{Cache}} C(e)\right) \setminus P$ and its byte
   sum `cache_only_bytes`.
3. If `cache_only_bytes <= budget`, retain all cache entries.
4. Otherwise, order `recipe_cache` entries by `(last_used_at ASC, created_at ASC,
   tree_digest ASC)`—excluding any entry produced or pinned by the currently
   executing command—and evict entries one by one, decrementing reference counts
   over $U$ to subtract newly orphaned chunk bytes, stopping as soon as
   `cache_only_bytes <= budget` (or when `recipe_cache` is empty).

If durable snapshots alone occupy more disk space than `budget`, `cache_only_bytes`
reaches `0` after evicting reconstructible cache entries, and GC stops without
touching any durable root, reporting the durable footprint separately so the
user sees clearly why disk usage remains above the cache cap.

#### Locking, Deletion Ordering, and Crash Safety

GC coordinates with all readers and writers through RFC 0002's OS `flock` at
`~/.loom/store/v1/lock`:

- **Read commands** acquire a **shared** lock for the full duration of catalog
  lookup and chunk materialization.
- **Explicit `loom gc`** acquires an **exclusive** lock, ensuring zero active
  readers can observe unlinked chunks and zero concurrent writers can race
  reachability calculation.
- **Strict delete-references-before-blobs ordering:**
  1. Verify there are no unindexed `snapshots/*.meta` files and collect active
     `journal/` roots.
  2. In a single SQLite transaction (`synchronous=FULL`), delete evicted
     `recipe_cache` / `recipe_cache_maps` rows, unreachable `objects` (`Tree`
     and `ChunkMap`), and corresponding `tree_edges` / `map_chunks` rows.
  3. **Only after** the SQLite commit succeeds, unlink the computed
     `SweepChunks` files from `chunks/xx/<blake3>` and remove orphaned temp
     files in `tmp/` (safe because the exclusive lock guarantees no active
     writer owns any file in `tmp/`).
  - *Crash property:* If Loom is killed after step 2 but before step 3 finishes,
    the store remains 100% consistent: no committed root references any deleted
    chunk, and the next `loom gc` sweeps the remaining orphan chunk files.
- **`loom gc --dry-run`:** Executes the exact same reachability and LRU
  selection query under a shared lock without mutating SQLite or unlinking
  files, printing durable roots preserved, cache entries slated for eviction,
  shared chunks protected, and exact reclaimable object/chunk counts and bytes.

#### Automatic Bounded Collection vs. Explicit `loom gc`

To prevent unbounded cache growth without surprising users with blocking pauses:

- When a cache budget is configured (via `~/.loom/config.toml` or CLI flag),
  cache-populating mutators (`loom lock`, `loom fetch`, cold `loom realize`)
  check an estimated `cache_only_bytes` counter after committing the new entry.
- If `cache_only_bytes` exceeds a **high-water mark** (`1.10 × budget`), Loom
  attempts a **non-blocking** upgrade/acquire of the exclusive store lock
  (`try_lock_exclusive`).
  - If another Loom process currently holds a shared or exclusive lock, auto-GC
    skips cleanly without error or delay.
  - If acquired, auto-GC runs a bounded LRU sweep targeting a **low-water mark**
    (`0.90 × budget`, hysteresis avoiding thrashing on every command), evicting
    only `recipe_cache` entries and unlinking their newly orphaned chunks.
- Explicit `loom gc` waits for the exclusive lock, sweeps all orphaned objects,
  chunks, and stale `tmp/` files unconditionally, and accepts `--dry-run`,
  `--cache-budget <size>`, and `--prune-cache` (evict all reconstructible cache
  entries down to 0 bytes while preserving every durable root).

### 7. CLI Surface Summary

| Command | Mutates Store? | Lock Mode | Purpose |
| --- | --- | --- | --- |
| `loom lock [--manifest <path>] [--artifact <name>] [--update]` | Yes (caches fetched trees) | Exclusive during commit | Resolve `loom.toml`, verify trust boundaries, write `loom.lock`. |
| `loom fetch [--manifest <path>] [--artifact <name>] [--frozen]` | Yes (on cache miss) | Shared on hit; exclusive on miss commit | Ensure locked `tree_digest`s are cached in `~/.loom/store`. |
| `loom realize <name>[:<subpath>] <target>` | On miss + batched recency | Shared during checkout; exclusive on miss | Materialize locked artifact (or subtree) as independent files via RFC 0002 checkout. |
| `loom forget <snapshot-id\|tag>` / `loom rm <snapshot-id\|tag>` | Yes | Exclusive | Remove durable root protection from a snapshot (removing its `.meta` export) or delete a tag so `loom gc` may reclaim it. |
| `loom gc [--dry-run] [--cache-budget <size>] [--prune-cache]` | No (`--dry-run`) / Yes | Shared (`--dry-run`) / Exclusive | Compute reachability, evict over-budget reconstructible cache entries, and sweep unreachable objects/chunks. |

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
  the compressed archive inside `~/.loom/store/v1/tmp/` before unpacking begins.
  Users on tight home partitions pay temporary disk overhead equal to the
  compressed ZIP size (unlike streaming `.tar.zst` / `.tar.gz`, which requires
  zero archive spooling).
- **Two-file ceremony for declarative artifacts.** Managing `loom.toml` and
  `loom.lock` outside the store adds a locking step compared to ad-hoc
  `loom ingest` or shell download scripts, though that separation is precisely
  what guarantees deterministic wipe-and-rebuild reproducibility.
- **Fail-closed strictness on legacy archives.** Rejecting exotic archive
  features (device nodes, FIFOs, escaping symlinks, case-folding or Windows
  reserved-name collisions, and v1 archive hardlinks) means some upstream
  tarballs built for rootful Linux extraction will fail to ingest rather than
  silently dropping metadata or producing unportable trees.
- **Loom-observed LRU is an imperfect proxy for workspace activity.** Because
  independent checkouts are ordinary files (`ax:independence-over-aliasing`),
  Loom cannot observe compilers or IDEs reading a checked-out directory. A
  cached recipe that was materialized months ago and used every day looks cold
  to Loom's LRU. The worst-case consequence is a cache miss and deterministic
  re-fetch from `loom.lock`, never data loss—which is why LRU applies strictly
  to reconstructible caches and never to durable snapshots.
- **Cache budgets measure store bytes, not CoW clone retention.** Evicting a
  reconstructible cache entry removes its unique chunks from `~/.loom/store`,
  but on APFS, Btrfs, or ReFS, physical filesystem extents cloned into existing
  checked-out working trees remain allocated by the OS until those working trees
  are deleted or overwritten. Telemetry and dry-run output must therefore report
  *store bytes reclaimed*, never promising total volume free-space change.

## Rationale and Alternatives

### Why Checkout-Directory "Leases" with `.loom-receipt` Fail as GC Roots

An earlier Loom architecture (`03-design-spec.md` / `04-action-plan.md`)
modeled garbage collection around checkout leases: every `loom checkout` wrote a
hidden `.loom-receipt` file into the target directory and registered its
absolute path in the store database; `loom gc` then scanned registered paths and
pruned any artifact whose `.loom-receipt` had disappeared.

That design fails in three independent ways:

1. **Deleting a working directory is often the exact moment you need the
   snapshot.** A developer runs `loom ingest ./build --name good-build`, deletes
   `./build` (`rm -rf ./build`) to test a clean rebuild, and expects to restore
   `good-build` if the experiment fails. Under lease-based GC, removing
   `./build` removes `.loom-receipt` and silently marks the only copy of
   `good-build` for deletion.
2. **Moving or renaming directories silently breaks path-keyed leases.** Running
   `mv ./project ./project-v2` or mounting a drive at a different letter leaves
   the store's `AbsPath` lease pointing at a nonexistent path, causing GC to
   treat an actively used workspace's backing snapshot as garbage.
3. **Workspace pollution violates `ax:independence-over-aliasing`.** Dropping
   hidden `.loom-receipt` files inside materialized directories dirties
   `git status`, alters directory hashes checked by build tools, and creates
   state users will inevitably delete when cleaning folders.

Making durability an explicit property of store roots (`durable` vs.
reconstructible `cache`), combined with batched Loom-side recency for caches,
eliminates all three failure modes while keeping materialized directories 100%
ordinary.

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

### Why Acquisition and Archive Interpretation Are Decoupled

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
stream boxing, or premature buffering.

### Why Not Unify Cache Eviction Across All Store Entries?

A simpler GC could assign every snapshot—remote or local—a single LRU
timestamp and evict the oldest entries whenever `~/.loom/store` exceeds a global
cap. We reject this directly under `ax:explicit-durability-boundaries`: a local
`loom ingest` or `loom sync` snapshot may be the user's only copy of gigabytes
of generated weights or build state. Turning cache pressure into silent deletion
of irreplaceable local state is unacceptable.

### What Happens If We Do Nothing?

Without RFC 0004, Loom remains a local-only snapshotting engine whose store
grows without bound. Users cannot declaratively pin remote toolchains or verify
wipe-and-rebuild determinism, and when `~/.loom/store` eventually fills their
disk, their only recourse is `rm -rf ~/.loom/store`—which destroys their durable
local snapshots along with everything else.

## Prior Art

- **Nix (`flake.nix` / `flake.lock`, fixed-output derivations, explicit GC roots):**
  Demonstrates the power of keeping declarative lockfiles outside the store,
  verifying cryptographic source and output hashes, and driving GC exclusively
  from explicit roots rather than ambient directory scans. Loom adopts those
  invariants while remaining daemonless, rootless, and independent-file-first
  (`ax:portability-and-reality-first`) without `/nix/store` symlink farms.
- **Cargo (`Cargo.toml` / `Cargo.lock`) and Bazel (`http_archive`):**
  Inform the two-file human-manifest / machine-lockfile workflow, sorted TOML
  lockfile diffs, and explicit archive transforms such as `strip_prefix` and
  subpath projection.
- **Git (`git gc`):**
  Proves that reachability-based garbage collection over content-addressed
  Merkle objects must walk explicit store roots (`refs`/tags) rather than
  tracking working trees, and must write/commit references carefully relative to
  object deletion.
- **OCI Image Specification (`DiffID` vs. layer digest, `.wh.` whiteouts):**
  Clarifies why container layers are tar changesets with dual byte-stream
  commitments rather than portable directory trees, preventing premature
  over-promising on Phase 3 compatibility.

## Unresolved Questions

### Load-Bearing Questions to Settle Before Stage 2 (Design Steering)

1. **`loom.toml` workspace and multi-artifact ergonomics:** Should v1 support a
   single project-level `loom.toml` with `[artifacts.<name>]` tables and one
   `loom.lock`, or also support multi-package workspaces (Cargo-style root
   `loom.lock` shared across member manifests) or standalone single-artifact
   recipe files (`toolchain.loom.toml`)?
2. **Default cache budget and automatic collection policy:** Should
   reconstructible cache eviction remain **opt-in** until the user sets a cache
   budget in `~/.loom/config.toml` (explicit, zero surprises), or ship with a
   built-in default ceiling (e.g., `20 GiB` or a percentage of volume capacity)?
   Relatedly, should bounded auto-GC run automatically after cache-populating
   fetches once a budget is set, or only when explicitly invoked via `loom gc`?
3. **ZIP spooling cap and temporary directory location:** What should the
   default spooling cap be for HTTPS `ZIP` archives inside
   `~/.loom/store/v1/tmp/` (e.g., `2 GiB` vs. equal to `max_compressed_bytes`)?
   Because chunks are streamed independently into `BlobStore`, should Loom allow
   redirecting ZIP spool files to an external scratch volume via `LOOM_TMPDIR`
   (unlike chunk staging in RFC 0002, which requires same-volume atomic rename)?
4. **CLI verb naming (`fetch` / `realize` / `checkout` and `forget` / `rm`):**
   Should materializing a locked recipe introduce a dedicated `loom realize`
   verb, or unify under RFC 0002's `loom checkout` (e.g.,
   `loom checkout recipe:<name>[:<subpath>] <target>` or `loom fetch` followed
   by `loom checkout <name> <target>`)? Similarly, should unpinning a durable
   snapshot/tag standardize on `loom forget` (emphasizing GC eligibility) or
   `loom rm` (more familiar to Docker/Git users)?
5. **TAR internal hardlinks (`EntryType::Link`) in v1:** Some real-world
   compiler toolchains (e.g., LLVM/Clang and Git release tarballs) encode
   identical binaries using backward-referencing TAR hardlinks. Should v1
   strictly reject `EntryType::Link` (fail-closed) or allow resolving valid
   backward-referencing internal tar hardlinks into duplicate independent RFC
   0001 `File` entries referencing the same `file_digest`?

### Implementation Details to Settle During Stage 2

- Exact SQLite DDL and indexes for `recipe_cache`, `recipe_cache_maps`, and
  batched recency flushing thresholds.
- Exact default ceilings for decompression bomb protection (`max_compressed_bytes`,
  `max_uncompressed_bytes`, `max_expansion_ratio`, `max_entries`) and the CLI /
  config override syntax.
- Synchronous HTTP retry/backoff policy in `ureq`, proxy handling
  (`HTTPS_PROXY` / `NO_PROXY`), and non-secret authentication hooks (e.g.,
  reading bearer tokens from environment variables or `.netrc` without ever
  writing credentials into `loom.toml` or `loom.lock`).

### Questions Requiring Real-Use Observation in Stage 3

- Whether pure LRU eviction over `cache_only_bytes` behaves well across mixed
  workloads, or whether a size-aware / LFU-weighted policy better avoids
  evicting small frequently-used tools when a single multi-gigabyte dataset is
  fetched once.
- Practical frequency of lock contention skipping opportunistic auto-GC sweeps
  under parallel CI jobs or IDE tasks sharing one `~/.loom/store`.

## Future Possibilities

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
- **Store Inspection & Budgeting UX:** Adding `loom status` / `loom cache stats`
  views breaking down durable bytes, cache-only bytes, and shared-chunk overlap
  across recipes and local snapshots.


