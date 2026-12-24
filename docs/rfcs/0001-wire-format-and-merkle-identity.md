---
stage: available
axioms:
  - ax:logical-identity-over-physical-layout
  - ax:independence-over-aliasing
  - ax:portability-and-reality-first
---

# RFC 0001: Canonical Wire Format and Per-Directory Merkle Identity

## Summary

This RFC defines Loom's canonical `v1` binary wire format (`LOOM`), specifying
two immutable, content-addressed metadata objects—per-directory Merkle `Tree`
objects (`kind = 1`) and separately addressed `ChunkMap` objects (`kind = 2`)—
together with typed BLAKE3 digest namespaces, deterministic `ChunkProfile`
pinning rules, and Loom's portable metadata profile `v1`. By separating a
file's logical identity (`file_digest = BLAKE3(raw_bytes)`) from its physical
chunking (`ChunkMap`), Loom guarantees reproducible cross-platform artifact
identities, structural subtree deduplication, partial subtree checkout
(`<ref>[:<subpath>]`) without reading untouched siblings, and future chunking
improvements that never invalidate existing lockfiles or pinned references.

## Motivation

Loom's core promise is that a developer or CI pipeline can describe a large
binary artifact once, pin it deterministically, materialize only the directory
subtree they need as ordinary independent files, and deduplicate overlapping
bytes across versions and projects. That promise collapses if the canonical
representation of an artifact is fragile, monolithic, or entangled with how
bytes happen to be sliced on disk.

Loom's initial architecture exploration
([`03-design-spec.md`](../per/0000-initial-architecture-review/original-gemini-exploration/03-design-spec.md))
exposed three concrete failure modes in a naive manifest format. That prototype
hashed a single monolithic `Manifest` struct serialized with `bincode`:

```rust
// Earlier prototype (rejected)
pub struct Manifest {
    pub created_at: u64,
    pub root: Directory, // nested Vec<Entry> containing Vec<ChunkRef>
}
```

In practice, that representation breaks down for every team trying to share or
pin build artifacts:

1. **Non-deterministic identity across repeated ingests.** Hashing `created_at`
   into the manifest means unpacking the exact same compiler tarball two
   seconds later produces a different root digest. Serializing with `bincode`
   compounds the problem: encoding details depend on crate version and
   configuration, and platform-dependent types like `PathBuf` or Unix `st_mode`
   bits leak host state into what should be a portable cryptographic identity.
2. **Logical identity coupled to physical chunking.** Embedding `Vec<ChunkRef>`
   directly inside file entries violates `ax:logical-identity-over-physical-layout`.
   If Loom later tunes FastCDC window bounds or introduces a format-aware
   chunker for ELF, Mach-O, or PE binaries, every rechunked file changes the
   artifact's root hash—breaking every `loom.lock` (see
   [RFC 0004](0004-declarative-recipes-and-retention.md)) and forcing downstream
   users to re-pin identical bytes.
3. **Monolithic reads and lost structural sharing.** A modern C++ or Rust
   toolchain easily contains tens of thousands of header files alongside a few
   large compiler binaries. When the entire hierarchy lives in one serialized
   blob, checking out only `<ref>:/bin` forces parsing every header entry in
   `include/`, and patching a single compiler binary rewrites the entire
   manifest instead of reusing untouched sibling directory objects.

Fixing all three problems at once requires a clean conceptual split before any
storage code is written: **logical artifact identity** belongs in a canonical,
portable, per-directory Merkle `Tree` referencing whole-file BLAKE3 digests,
while **physical reconstruction layout** belongs in separately content-addressed
`ChunkMap` objects keyed by `(file_digest, profile_id)` and pinned by local
snapshots.

## Guide-Level Explanation

To see how the two layers fit together, follow a concrete artifact through
Loom: two point releases of an LLVM/Clang toolchain, `llvm-19.1.0` and
`llvm-19.1.1`.

```text
llvm-19.1.0/
├── bin/
│   ├── cc -> clang           (relative symlink)
│   └── clang                 (file, executable=1, 94,371,840 bytes)
├── include/
│   └── ...                   (18,000 C++ headers; unchanged in 19.1.1)
├── lib/
│   └── libclang.so           (file, executable=0, 62,914,560 bytes)
└── share/
    └── LICENSE.TXT           (file, executable=0, 14,982 bytes)
```

### Layer 1: Per-Directory Merkle `Tree` Objects (Logical Identity)

Instead of flattening the toolchain into a single document, Loom encodes each
directory as its own immutable `Tree` object (`kind = 1`) whose entries are
strictly sorted by raw UTF-8 name bytes. Each entry is one of three variants:
a child `Directory(tree_digest)`, a `File(executable, size, file_digest)`, or a
`Symlink(target)`.

```text
root Tree (tree_digest_19_1_0)
 ├── "bin"     -> Directory(tree_bin_19_1_0)
 │                 ├── "cc"    -> Symlink("clang")
 │                 └── "clang" -> File(exec=1, 94_371_840, file_digest_clang_0)
 ├── "include" -> Directory(tree_include)
 │                 └── ... (nested Tree objects)
 ├── "lib"     -> Directory(tree_lib_19_1_0)
 │                 └── "libclang.so" -> File(exec=0, 62_914_560, file_digest_so_0)
 └── "share"   -> Directory(tree_share)
                   └── "LICENSE.TXT" -> File(exec=0, 14,982, file_digest_license)
```

Notice what is *not* anywhere in this graph: there are no timestamps, no Unix
owner IDs, no inode numbers, and no chunk lists. `bin`'s `Tree` records only
that `"clang"` is executable, is `94,371,840` bytes long, and has whole-file
digest `file_digest_clang_0 = BLAKE3(clang_bytes)`.

When `llvm-19.1.1` ships with fixes to `bin/clang` and `lib/libclang.so` while
leaving `include/` and `share/` untouched, Loom creates new `Tree` objects only
along the modified spine (`bin/`, `lib/`, and the new root):

```text
root Tree (tree_digest_19_1_1)
 ├── "bin"     -> Directory(tree_bin_19_1_1)     <-- new Tree
 ├── "include" -> Directory(tree_include)        <-- exact same tree_digest!
 ├── "lib"     -> Directory(tree_lib_19_1_1)     <-- new Tree
 └── "share"   -> Directory(tree_share)          <-- exact same tree_digest!
```

All 18,000 header entries under `include/` are deduplicated structurally by a
single 32-byte `tree_digest`.

### Subtree Addressing Without Reading Untouched Siblings

Because every directory is independently content-addressed, Loom can address
and materialize any subtree directly:

```sh
loom checkout llvm-19.1.1:/bin ./local-bin
# Equivalent shorthand (leading `/` is optional):
loom checkout llvm-19.1.1:bin ./local-bin
```

Identifier names (local pins, tags, and `loom.toml` artifact names) forbid `:`
and reserved prefixes, while explicit prefixes (`blake3:`, `b3:`, `pin:`,
`lock:`) consume through the next `:` before splitting an optional `:<subpath>`
(for example, `blake3:<64-hex>:/bin` or `pin:llvm-19.1.1:bin`). To satisfy this
checkout, Loom loads the root `Tree` for `llvm-19.1.1`, finds the `"bin"` entry
in sorted order, loads `tree_bin_19_1_1`, and materializes `cc` and `clang`.
The `Tree` objects for `include/`, `lib/`, and `share/` are never fetched,
decoded, or walked.

Subtree projection also illustrates why symlink safety is evaluated relative to
the projected root. Canonical wire symlink targets use POSIX `/` separators
exclusively (forbidding `\` on the wire), and Loom validates every symlink by
resolving intermediate symlink components *within the projected `Tree`* (with
cycle detection and a bounded hop limit), paired with
[RFC 0002](0002-local-store-and-materialization.md)'s no-follow checkout
guarantee. In the example above, `bin/cc -> clang` stays inside `./local-bin`,
so the subtree checkout succeeds. If instead `bin/cc` pointed to
`../lib/clang/bin/clang`, that symlink would stay within the full toolchain
root when checking out `llvm-19.1.1`, yet escape `./local-bin` when checking
out `llvm-19.1.1:/bin`; likewise, chained links such as `a/b/up -> ../..` plus
`a/b/escape -> up/../../etc/passwd` would escape even though each target looks
harmless lexically in isolation. Loom therefore resolves symlink chains against
the actual root being projected, fails closed on any cycle or root escape, and
rejects checking out a `<ref>[:<subpath>]` that resolves directly to a bare
`Symlink` with no enclosing root.

### Layer 2: Separate `ChunkMap` Objects (Physical Reconstruction)

When Loom needs the bytes of `bin/clang`, it looks up a `ChunkMap` object
(`kind = 2`) for `file_digest_clang_0` under the active chunking profile
(`profile_id = 1`, FastCDC v2020, backed by Loom's append-only profile
registry):

```text
ChunkMap (map_digest_clang_0)
  file_digest : file_digest_clang_0
  size        : 94,371,840
  profile_id  : 1 (FastCDC v2020, norm=1, seed=0, pinned Gear table)
  chunks      : [
    (524_288, chunk_digest_a),
    (612_096, chunk_digest_b),
    ...
    (184_320, chunk_digest_z),
  ]
```

Between `llvm-19.1.0` and `llvm-19.1.1`, `clang`'s whole-file `file_digest`
changes, so `tree_bin_19_1_1` points to `file_digest_clang_1`. Yet because
FastCDC resynchronizes after localized binary edits, most `(length,
chunk_digest)` entries in `map_digest_clang_1` reference the exact same raw
chunks already stored for `19.1.0`.

Now suppose that a year later Loom registers `profile_id = 2`, an
ELF-section-aware chunker that cuts cleanly on binary section headers for even
better cross-build deduplication. Because `ChunkMap` stores a compact
`profile_id: u32` rather than a FastCDC-specific parameter tuple, adding a
non-FastCDC chunker requires no wire union. Rechunking `llvm-19.1.1`'s
`bin/clang` produces a new `ChunkMap` with a new `map_digest` and new chunks—
**yet `file_digest_clang_1` does not change by a single bit**. Consequently,
`tree_bin_19_1_1` and the root `tree_digest_19_1_1` remain identical. Every
existing `loom.lock` continues to verify without modification.

To keep local verification and garbage collection unambiguous when multiple
profiles coexist for the same file, Loom distinguishes two roles for a
`ChunkMap`:

- **`(file_digest, profile_id)` is a lookup key** used during ingest or cache
  queries to find an existing chunking of a file under a chosen profile.
- **`map_digest = BLAKE3(framed_bytes)` is the content-addressed digest** of a
  specific `ChunkMap` object. Local snapshot records (defined in
  [RFC 0002](0002-local-store-and-materialization.md))—and the independent
  checksummed `snapshots/<id>.meta` disaster-recovery exports written for
  Tier 1 explicit pins (`loom pin` / `--name`)—pin exact `map_digest`
  selections per file so three-tier GC
  ([RFC 0004](0004-declarative-recipes-and-retention.md)) always walks a single
  unambiguous chunk set for every retained root.

### Portable Metadata, No Silent Normalization, and Platform Compatibility

To uphold `ax:portability-and-reality-first`, `Tree` v1 captures only the
metadata that has consistent, lossless semantics across Linux, macOS, and
Windows: UTF-8 relative paths, directory/file/symlink kind, a single file
executable bit, file size, and whole-file BLAKE3 digest. It intentionally
excludes `mtime`, `uid`/`gid`, inode identity, ACLs, and extended attributes.
Likewise, Loom never silently rewrites filenames—it neither folds ASCII case
nor converts between Unicode NFC and NFD. Names are hashed as exact UTF-8 byte
sequences.

Because real cross-platform teams often need to cache Linux OCI layers or
cross-compilation sysroots on macOS and Windows laptops *without* sacrificing
early authoring checks for cross-platform recipes, Loom adopts a
Bundler/Cargo-style three-stage platform compatibility split:

1. **Storage validity (`Tree` Tier A):** Any valid UTF-8 POSIX-style tree is
   universally storable in `~/.loom/store` on any OS because chunks are named
   by BLAKE3 hex and directory entries live inside SQLite rather than host
   filesystem paths.
2. **Declared target compatibility (`loom lock`, [RFC 0004](0004-declarative-recipes-and-retention.md)):**
   Recipes in `loom.toml` declare `platforms = ["linux", "macos", "windows"]`
   (defaulting to all three if omitted). `loom lock` computes Tier B
   portability facts (Windows reserved names/characters, case collisions,
   NFC/NFD collisions) over every `Tree` entry, fails fast during authoring if
   the artifact violates its declared platforms, and records those portability
   facts in `loom.lock`.
3. **Target-volume projection (`loom checkout`, [RFC 0002](0002-local-store-and-materialization.md)):**
   Before writing a single file, `loom checkout` checks the requested subtree
   fail-closed against the actual destination filesystem—honoring case-sensitive
   APFS or NTFS per-directory case sensitivity where available, and allowing
   clean subtrees like `linux-sdk:/usr/bin` to materialize on macOS or Windows
   even if another directory in the same root is Linux-only.

### Boundary with Sibling RFCs

RFC 0001 owns only the canonical wire grammar, digest definitions, object
invariants, `ChunkProfile` registry and pinning contract, and portable
metadata/path rules:

- **[RFC 0002](0002-local-store-and-materialization.md)** owns `~/.loom/store/v1/`
  on-disk storage, the `BlobStore` trait, the SQLite catalog and Tier 1
  `snapshots/<id>.meta` rebuild exports, CoW/streaming `loom checkout` (with
  fail-closed target-volume Tier B checks and no-follow symlink creation), and
  the benchmark gate that picks the final `(min, avg, max)` bounds for
  `profile_id = 1`.
- **[RFC 0003](0003-sync-and-crash-recovery.md)** owns `loom sync` quiescence,
  three-class host metadata handling, sibling staging, journaled directory swap,
  and crash recovery.
- **[RFC 0004](0004-declarative-recipes-and-retention.md)** owns `loom.toml` /
  `loom.lock` (including declared `platforms` checks and recorded Tier B
  portability facts), HTTP/TAR/ZIP acquisition adapters, and three-tier
  retention GC (Tier 1 explicit pins and named snapshots via `loom pin` /
  `loom unpin`, Tier 2 live `loom.lock` roots, Tier 3 budget-evictable caches).

## Reference-Level Explanation

### 1. Primitive Types and Common `LOOM` v1 Header

All Loom canonical metadata objects are encoded as byte sequences using a small,
fixed, little-endian binary grammar with no implicit padding, no alignment
bytes, and no optional fields.

#### Primitives

| Type | Wire Encoding | Constraints |
|---|---|---|
| `u8` | 1 unsigned byte | Value-specific per field |
| `u32` | 4 bytes, unsigned little-endian | — |
| `u64` | 8 bytes, unsigned little-endian | — |
| `Digest` | 32 raw bytes (`[u8; 32]`) | Raw BLAKE3-256 output; no length prefix, no hex |
| `String` | `len: u32` followed by `len` bytes | `len` is UTF-8 byte count (not code points); bytes MUST be valid UTF-8; no NUL terminator |

#### Common Object Header (6 Bytes)

Every canonical metadata object begins with a 6-byte header:

```text
Offset  Size  Field     Value / Meaning
0       4     magic     b"LOOM" (0x4C, 0x4F, 0x4F, 0x4D)
4       1     version   1 (u8)
5       1     kind      1 = Tree, 2 = ChunkMap (3..=255 reserved)
```

#### Strict Canonical Decoding Rules

Decoders MUST enforce all of the following rules and return an error on any
violation:

1. **Exact header match:** `magic` MUST equal `b"LOOM"`, `version` MUST equal
   `1`, and `kind` MUST match the expected object kind (or a known v1 kind when
   dispatching generically).
2. **Bounds and overflow safety:** Every length read (`len`, `entry_count`,
   `chunk_count`) MUST be checked against remaining input bytes using checked
   arithmetic before allocation or slicing. A decoder MUST never pre-allocate a
   `Vec` directly from an untrusted `entry_count` or `chunk_count` larger than
   the minimum bytes required to represent that many entries.
3. **No trailing bytes:** After decoding the final field of the object body, the
   remaining byte count MUST be `0`. Any trailing byte is a fatal decode error.
4. **Bijective round-trip canonicality:** Every valid in-memory `Tree` or
   `ChunkMap` encodes to exactly one byte sequence, and re-encoding any validly
   decoded byte sequence MUST yield byte-for-byte identical output.

### 2. Digest Definitions and Typed Namespace Separation

Loom uses standard, unkeyed **BLAKE3-256** (`blake3` 32-byte digest) for all
content addressing, with typed framing separating raw payloads from metadata
objects:

| Digest Role | Rust Newtype | Computation |
|---|---|---|
| Whole file payload | `FileDigest` | `BLAKE3(file_raw_bytes)` |
| Individual chunk payload | `ChunkDigest` | `BLAKE3(chunk_raw_bytes)` |
| Directory tree object | `TreeDigest` | `BLAKE3(tree_framed_bytes)` (starts with `LOOM\x01\x01`) |
| File chunk map object | `MapDigest` | `BLAKE3(chunkmap_framed_bytes)` (starts with `LOOM\x01\x02`) |

#### Namespace Separation Properties

1. **Metadata kinds are cryptographically disjoint.** Because every `Tree`
   starts with `b"LOOM\x01\x01"` and every `ChunkMap` starts with
   `b"LOOM\x01\x02"`, no valid `Tree` and `ChunkMap` can share a byte sequence;
   under BLAKE3 collision resistance, `TreeDigest` and `MapDigest` values never
   collide across kinds, and every exported metadata blob is self-identifying.
2. **Standard tooling interoperability and zero-rehash single-chunk ingest.**
   Hashing raw file and chunk bytes with plain `BLAKE3` means any checked-out
   file or loose chunk file can be verified directly with standard `b3sum`, and
   every single-chunk file satisfies `FileDigest == ChunkDigest`, allowing
   [RFC 0002](0002-local-store-and-materialization.md) to hash small files once
   rather than twice.
3. **Typed storage and API boundary.** Because `BLAKE3(raw_bytes)` is unkeyed,
   a user workspace that literally stores a serialized Loom `Tree` test fixture
   as a regular file produces a `FileDigest` numerically equal to that fixture's
   `TreeDigest`. Loom handles this cleanly by keeping payload and metadata
   namespaces strictly separated at both the Rust type layer (`FileDigest`,
   `ChunkDigest`, `TreeDigest`, `MapDigest`) and the storage layer (raw chunks
   in `BlobStore` vs. typed `objects(kind, digest, bytes)` in the catalog per
   [RFC 0002](0002-local-store-and-materialization.md)). A raw user file can
   never be interpreted as a `Tree` or `ChunkMap`, and deleting a raw chunk
   never deletes a metadata object.

#### Canonical Textual Digest, `snapshot_id`, Identifier Rules, and `<ref>[:<subpath>]` Grammar

1. **Canonical textual digest syntax:** Everywhere Loom emits a textual BLAKE3
   digest—CLI output, `loom.lock` (`recipe_digest`, `tree_digest`,
   `source.blake3`), `.loom-journal` integrity headers, and `.meta`
   diagnostics—it MUST use `blake3:<64-lowercase-hex>`
   (`^blake3:[0-9a-f]{64}$`). (Where `loom.lock` records an optional upstream
   SHA-256 checksum, [RFC 0004](0004-declarative-recipes-and-retention.md) uses
   the parallel `sha256:<64-lowercase-hex>` syntax.) CLI inputs accepting a
   digest MUST accept:
   - canonical `blake3:<64-hex>`,
   - shorthand `b3:<64-hex>`,
   - bare `<64-hex>`, and
   - an unambiguous hex prefix of length `>= 8` hex characters (either prefixed
     with `blake3:` / `b3:` or bare when unambiguous against stored digests and
     identifiers).
   Uppercase hex characters are accepted on CLI input and normalized to
   lowercase internally.
2. **Canonical `snapshot_id` format:** Every local or remote snapshot uses the
   identifier format `snap_<26-UPPERCASE-ULID>` (matching
   `^snap_[0-9A-HJKMNP-TV-Z]{26}$`, e.g., `snap_01J9K7P2M4N6Q8R0S2T4V6W8X0`)
   consistently across the SQLite catalog, `snapshots/<snapshot_id>.meta`,
   journals, and CLI output.
3. **Unified identifier naming rules (pin/tag names and `loom.toml` artifact
   names):** Local pin/tag names (`loom pin`, `--name`) and `loom.toml`
   artifact names share one grammar:
   - MUST match `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$` (1 to 128 ASCII characters;
     starts with an ASCII alphanumeric; forbids `:`, `/`, `\`, whitespace, and
     leading `-`, `.`, or `_`).
   - MUST NOT be a 64-character lowercase hexadecimal string
     (`^[0-9a-f]{64}$`), preventing collisions with bare BLAKE3 digests.
   - MUST NOT equal any reserved prefix (`blake3`, `b3`, `pin`, `lock`) and
     MUST NOT start with `snap_` (reserving the `snapshot_id` namespace).
4. **Prefix-aware `<ref>[:<subpath>]` parser:** Artifact references support
   optional subtree addressing in the form `<ref>[:<subpath>]`, where `<ref>`
   resolves to a root `TreeDigest` via a local pin/tag name, a `snapshot_id`, a
   digest, or an artifact name in the current project's `loom.lock` (per
   [RFC 0002](0002-local-store-and-materialization.md) and
   [RFC 0004](0004-declarative-recipes-and-retention.md)). Because canonical
   digests (`blake3:<hex>`) and explicit namespace qualifiers (`b3:<hex>`,
   `pin:<name>`, `lock:<name>`) themselves contain `:`, parsing proceeds in two
   explicit cases:
   - **Prefixed `<ref>`:** If the input starts with `blake3:`, `b3:`, `pin:`,
     or `lock:`, consume that prefix plus the following digest or identifier up
     to the **next** `:` (if any); everything strictly after that second `:` is
     `<subpath>`. For example, `blake3:5ed249c6...:/bin` parses as
     `ref = blake3:5ed249c6...`, `subpath = /bin`, and `pin:llvm-19.1.1:bin`
     parses as `ref = pin:llvm-19.1.1`, `subpath = bin`.
   - **Unprefixed `<ref>`:** Otherwise, split on the **first** `:` (if any)
     into `<ref>` and optional `<subpath>`.
   - **Subpath normalization and validation:**
     - When no `:` subpath separator is present, or when `<subpath>` is `/`,
       the target is the root `Tree` itself.
     - When a subpath separator `:` is present, `<subpath>` MUST NOT be empty
       (reject `ref:`, `pin:foo:`, `blake3:<hex>:`).
     - Otherwise, strip a single optional leading `/` so `ref:/subpath` and
       `ref:subpath` parse identically (for example, `llvm-19.1.1:/bin` and
       `llvm-19.1.1:bin` both resolve to `["bin"]`). Split the remainder on `/`
       into path segments. Every segment MUST satisfy Tier A entry-name rules
       (non-empty, not `.`, not `..`, no `\`, no NUL, valid UTF-8), rejecting
       empty segments such as `//bin`, `bin//clang`, or trailing slashes rather
       than silently collapsing them.
5. **Cross-namespace disambiguation on `loom checkout`:** If an unprefixed
   `<ref>` matches both an active Tier 1 pin and an artifact in the current
   project's `loom.lock` pointing to different `TreeDigest`s, `loom checkout`
   MUST fail closed and instruct the user to pass `pin:<name>` or `lock:<name>`
   (or `--manifest <path>`, which scopes bare names to that lockfile) rather
   than silently shadowing one with the other.

### 3. `Tree` Object (`kind = 1`)

A `Tree` object represents a single directory in a Merkle DAG.

#### Wire Grammar

```text
Tree :=
  magic:       [u8; 4] = b"LOOM"
  version:     u8      = 1
  kind:        u8      = 1
  entry_count: u32
  entries:     [TreeEntry; entry_count]

TreeEntry :=
  name:        String                 # u32 byte len + UTF-8 bytes
  tag:         u8                     # 1 = Directory, 2 = File, 3 = Symlink
  payload:     TreeEntryPayload(tag)

TreeEntryPayload(1) :=                # Directory
  tree_digest: Digest                 # [u8; 32]

TreeEntryPayload(2) :=                # File
  executable:  u8                     # 0 = non-executable, 1 = executable
  size:        u64                    # exact file length in bytes
  file_digest: Digest                 # [u8; 32], BLAKE3(file_raw_bytes)

TreeEntryPayload(3) :=                # Symlink
  target:      String                 # u32 byte len + UTF-8 bytes (relative)
```

#### Invariants

1. **Strict UTF-8 byte ordering and uniqueness:** For every index `i` with
   `1 <= i < entry_count`, `entries[i - 1].name.as_bytes() <
   entries[i].name.as_bytes()` MUST hold using unsigned lexicographic byte
   comparison. Strict `<` simultaneously enforces canonical sort order and
   rejects duplicate sibling names in a single linear decode pass. Note that
   unlike Git, directory names are sorted purely by their raw name bytes with
   no synthetic trailing `'/'`.
2. **Entry name validity:** Every `name` MUST satisfy all Tier A universal wire
   rules in Section 6.
3. **Tag and payload validity:**
   - `tag` MUST be `1`, `2`, or `3`.
   - For `File` (`tag = 2`), `executable` MUST be `0` or `1`; any value `>= 2`
     is a decode error.
   - For `File` (`tag = 2`) with `size == 0`, `file_digest` MUST equal
     `BLAKE3(b"")`
     (`blake3:af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262`).
   - For `Symlink` (`tag = 3`), `target` MUST satisfy wire-level symlink
     validity in Section 6.
4. **Canonical empty directory:** An empty directory is valid (`entry_count = 0`)
   and encodes to the exact 10-byte sequence:
   - Hex bytes: `4c4f4f4d010100000000` (`b"LOOM\x01\x01\x00\x00\x00\x00"`)
   - Canonical `tree_digest`:
     `blake3:5ed249c62c8516083fa0070bec7109ef4f9ea99ac8cc77d2ca39d602215a5f89`
5. **DAG acyclicity and traversal depth:** Because `tree_digest` hashes child
   `tree_digest`s, a cycle requires a BLAKE3 collision. Nevertheless, recursive
   tree walkers MUST enforce a maximum nesting depth limit (settled in Stage 2)
   to prevent stack exhaustion on crafted deeply nested graphs.

#### Subtree Resolution Contract

Resolving `(root_tree_digest, [seg_0, seg_1, ..., seg_{k-1}])` walks one `Tree`
object per path segment:

1. Start at `current = root_tree_digest`.
2. For each segment `seg_i`:
   - Load and strictly decode `Tree(current)`.
   - Locate `seg_i` via binary search over `entries` (valid because `entries`
     is strictly sorted by raw UTF-8 bytes).
   - If absent, fail closed as a missing path.
   - If `i < k - 1`, the matched entry MUST be `Directory(child_digest)`; if it
     is a `File` or `Symlink`, fail closed (Loom does not follow symlinks while
     resolving `<ref>[:<subpath>]`). Set `current = child_digest`.
   - If `i == k - 1`, return the matched `TreeEntry` (a `Directory`, `File`, or
     `Symlink`). Note that `loom checkout` MUST fail closed if the resolved
     entry is a bare `Symlink`, because a single symlink has no enclosing
     checkout root against which containment can be enforced (single-`File`
     checkout is supported per
     [RFC 0002](0002-local-store-and-materialization.md)).
3. Sibling `Directory` entries not on `[seg_0, ..., seg_{k-1}]` MUST NOT be
   fetched or decoded during resolution or subtree materialization.

### 4. `ChunkMap` Object (`kind = 2`)

A `ChunkMap` object records one deterministic chunking of a whole file under a
specific `ChunkProfile`.

#### Wire Grammar

```text
ChunkMap :=
  magic:       [u8; 4] = b"LOOM"
  version:     u8      = 1
  kind:        u8      = 2
  file_digest: Digest                 # [u8; 32], BLAKE3(file_raw_bytes)
  size:        u64                    # exact file length in bytes
  profile_id:  u32                    # registered ChunkProfile identifier
  chunk_count: u32                    # 0 iff size == 0
  chunks:      [ChunkEntry; chunk_count]

ChunkEntry :=
  length:       u32                   # chunk byte length; MUST be > 0
  chunk_digest: Digest                # [u8; 32], BLAKE3(chunk_raw_bytes)
```

#### Structural Invariants (Enforced on Decode)

1. **Empty file canonical form and catalog exemption:** If `size == 0`, then
   `chunk_count` MUST be `0`, `chunks` MUST be empty, and `file_digest` MUST
   equal `BLAKE3(b"")`
   (`blake3:af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262`).
   For `profile_id = 1`, the canonical empty-file `ChunkMap` is 54 bytes:
   - Hex bytes:
     `4c4f4f4d0102af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f326200000000000000000100000000000000`
   - Canonical `map_digest`:
     `blake3:6da0e27bf0c47f640efa68701ecf3ee49959ec27893e1bebcbef82bb8a2917f7`

   While this canonical 54-byte empty `ChunkMap` exists in the wire grammar for
   completeness, empty files (`size == 0`, `BLAKE3(b"")`) have zero chunks and
   are **exempt** from requiring a stored `ChunkMap` object or `snapshot_maps`
   row in [RFC 0002](0002-local-store-and-materialization.md)'s catalog.
   Materialization writes any `size == 0` file directly after verifying its
   `file_digest` equals `BLAKE3(b"")`.
2. **Non-empty file invariant:** If `size > 0`, then `chunk_count` MUST be
   `>= 1`.
3. **Strictly positive chunk lengths:** Every `ChunkEntry.length` MUST satisfy
   `length > 0`. Zero-length chunks are forbidden because they would allow
   non-canonical duplicate encodings of the same file.
4. **Checked length sum:** Accumulating `entry.length as u64` over all entries
   using checked `u64` addition MUST NOT overflow and MUST equal `size`.
5. **Single-chunk digest consistency:** When `chunk_count == 1`,
   `chunks[0].length as u64 == size` (implied by rule 4) and
   `chunks[0].chunk_digest` MUST equal `file_digest`.
6. **No wire offsets:** Byte offsets are intentionally omitted from
   `ChunkEntry` and derived as the monotonic prefix sum of `length`. This saves
   8 bytes per chunk and makes overlapping or gapped chunk ranges unrepresentable
   on the wire.

#### Lookup Key vs. Pinned Identity

- **`(file_digest, profile_id)` is a lookup key.** During ingest, Loom queries
  whether a verified `ChunkMap` already exists for `(file_digest,
  active_profile_id)` to avoid redundant re-chunking or metadata duplication.
- **`map_digest = BLAKE3(framed_bytes)` is the pinned object identity.** A
  single `file_digest` may simultaneously have multiple valid `ChunkMap` objects
  in a store (for example, under `profile_id = 1` and a future `profile_id = 2`,
  or imported from peers using different profiles). Therefore:
  - Local snapshot records ([RFC 0002](0002-local-store-and-materialization.md))—
    and the independent checksummed `snapshots/<snapshot_id>.meta` exports
    written for every Tier 1 explicit pin or named snapshot (`loom pin` /
    `--name`)—pin the exact `map_digest` selected for each non-empty file
    (empty files are exempt as noted above), giving three-tier GC
    ([RFC 0004](0004-declarative-recipes-and-retention.md)) an unambiguous
    reachability graph across Tier 1 explicit pins, Tier 2 live `loom.lock`
    roots, and Tier 3 budget-evictable caches:
    `root -> Tree -> ... -> File(file_digest) + pinned map_digest -> ChunkMap -> chunk_digest`s.
  - Declarative lockfiles (`loom.lock`, [RFC 0004](0004-declarative-recipes-and-retention.md))
    pin only `tree_digest`—never `map_digest` or `profile_id`—so any machine can
    reconstruct and chunk the artifact under its local profile while verifying
    the exact same logical identity.

#### Structural vs. Cryptographic Verification

Decoding a `ChunkMap` verifies structural invariants (rules 1–5 above) without
reading chunk payloads. Full cryptographic verification occurs when ingesting
or streaming chunks during materialization ([RFC 0002](0002-local-store-and-materialization.md)):
for every entry `i`, the reader verifies `chunk_bytes.len() == chunks[i].length`
and `BLAKE3(chunk_bytes) == chunks[i].chunk_digest`, while feeding all bytes in
order into a whole-file hasher and asserting `final_digest == file_digest`
before publishing the materialized file.

Importantly, checkout verification checks chunk hashes and whole-file hash,
**not** whether cut boundaries satisfy the chunking algorithm of `profile_id`.
A consumer reconstructing a file from a valid `ChunkMap` only cares that the
concatenated chunks cryptographically match `file_digest`; `profile_id` governs
deterministic chunk generation at ingest so independent producers converge on
identical chunks and `map_digest`s.

### 5. `ChunkProfile` Registry and Pinning Semantics

`ChunkMap` identifies its chunking profile with a compact 4-byte
`profile_id: u32` backed by an **append-only profile registry** frozen in code
and canon (rather than embedding a FastCDC-specific parameter tuple on the
wire). `profile_id = 0` is reserved; `profile_id = 1` is assigned to the
FastCDC v2020 baseline; future profiles—including non-FastCDC format-aware
chunkers whose parameters do not fit a `(min, avg, max)` tuple—receive
monotonically allocated identifiers (`>= 2`) without changing `ChunkMap`'s wire
grammar. Once a `profile_id` is frozen, its algorithm and parameters MUST NEVER
change; any parameter change receives a new `profile_id`.

Although logical artifact identity (`Tree`) is completely independent of
chunking, cross-machine chunk deduplication and deterministic `map_digest`
generation require that every registered `profile_id` pin exact cut points down
to the byte.

A registered FastCDC `ChunkProfile` MUST pin all of the following parameters:

1. **Algorithm and version:** FastCDC `v2020` (normalized content-defined
   chunking; baseline Rust implementation `fastcdc` (`v2020`)).
2. **Normalization level:** `1` (`Normalization::Level1`).
3. **Seed and Gear table:** `seed = 0` with an explicitly pinned 256-entry
   `[u64; 256]` Gear hash table. Implementations MUST NOT rely on runtime
   randomness or unpinned library defaults that could shift silently across
   dependency upgrades.
4. **Per-file reset:** Rolling hash state resets to its initial state at byte
   offset `0` of every file; chunk boundaries of one file never depend on
   previously ingested files or traversal order.
5. **Size bounds `(min_size, avg_size, max_size)`:** Must satisfy
   `0 < min_size <= avg_size <= max_size <= u32::MAX`.
   - **Baseline candidate for `profile_id = 1`:** `min = 128 KiB` (`131,072`),
     `avg = 512 KiB` (`524,288`), `max = 2048 KiB` (`2,097,152`).
   - **Freeze gate:** `profile_id = 1` is permanently frozen only after the
     Stage 2 empirical benchmark suite
     ([RFC 0002](0002-local-store-and-materialization.md) §6) compares
     `64/256/1024`, `128/512/2048`, and `256/1024/4096` KiB across real
     toolchains, dependency upgrades, incremental builds, and shifted large
     binaries (required before Stage 3 `available`).
6. **Single-chunk equivalence invariant:** Because FastCDC `v2020` never emits a
   cut before `min_size`, any file with `0 < size <= min_size` mathematically
   produces exactly one chunk spanning `[0..size)`. Bypassing `StreamCDC`'s
   2 MiB internal buffer for files `<= min_size` ([RFC 0002](0002-local-store-and-materialization.md))
   is therefore guaranteed to emit the exact same `ChunkMap` bytes and
   `map_digest`.
7. **Golden boundary test vectors:** Every registered `profile_id` MUST ship
   with cross-platform golden test vectors verified on Linux, macOS, and
   Windows CI covering:
   - Empty input (`0` bytes) and `1`-byte input;
   - Boundary lengths `min - 1`, `min`, `min + 1`, `max - 1`, `max`, `max + 1`;
   - All-zero buffers exceeding `2 * max_size` (testing forced `max_size` cuts);
   - Deterministic PRNG-generated multi-megabyte buffers;
   - Prefix-insertion resynchronization vectors verifying identical trailing
     `(length, chunk_digest)` runs after inserting arbitrary bytes near offset 0.

### 6. Portable Metadata Profile v1, Entry Names, and Symlinks

#### Included vs. Excluded Metadata

| Category | Status in v1 `Tree` | Rationale |
|---|---|---|
| Relative UTF-8 entry name | **Included** | Core logical path identity |
| Entry kind (`Directory`, `File`, `Symlink`) | **Included** | Portable filesystem structure |
| File executable bit (`0` or `1`) | **Included** | Needed for binaries/scripts on POSIX; safely ignored on Windows |
| File byte length (`size: u64`) | **Included** | Enables size budgeting, progress, and `ChunkMap` verification |
| Whole-file digest (`file_digest`) | **Included** | Logical content identity independent of chunking |
| Relative symlink target (`String`) | **Included** | Common in Unix toolchains and shared library sonames |
| `mtime` / `atime` / `ctime` / `btime` | **Excluded** | Destroys reproducibility across builds and extractions |
| `uid` / `gid` / usernames / Windows SIDs | **Excluded** | Host-local identity; rootless portability |
| Fine-grained mode bits (`0o777` beyond `+x`, `setuid`/`setgid`/`sticky`) | **Excluded** | Non-portable across Windows and umask conventions |
| Inode numbers (`st_ino`), `st_dev`, hardlink groups (`nlink > 1`) | **Excluded** | Violates `ax:independence-over-aliasing` and host independence |
| POSIX / NTFS ACLs, `xattr`s, macOS FinderInfo / resource forks, NTFS ADS | **Excluded** | Host-specific and opaque; Class 2/3 metadata fails closed by default on `loom sync` while Class 1 kernel bookkeeping xattrs are ignored ([RFC 0003](0003-sync-and-crash-recovery.md)) |
| FIFOs, sockets, block/char devices, non-symlink reparse points | **Excluded** | Non-portable special files; rejected fail-closed |

For both local Unix ingest ([RFC 0002](0002-local-store-and-materialization.md))
and TAR/ZIP archive unpacking
([RFC 0004](0004-declarative-recipes-and-retention.md)), a regular file's
`executable` bit is frozen as `executable = (mode & 0o100) != 0` (the
owner-execute bit, matching Git's convention), and `0` otherwise. Enforcing one
rule across both local ingest and archive unpacking guarantees that
`loom ingest` of an unpacked archive and `loom lock` of the same archive always
produce identical `TreeDigest`s. On Unix checkout, files materialize as ordinary
user-writable files with `0o755` (for `executable = 1`) or `0o644` (for
`executable = 0`), subject to process umask (per
[RFC 0002](0002-local-store-and-materialization.md)).

#### Platform Compatibility Split: Tier A Storage Validity and Tier B Portability Checks

Loom **never silently normalizes** filenames (no case folding, no NFC/NFD
rewriting, no stripping trailing spaces or dots). Instead, it follows a
Bundler/Cargo-style three-stage platform compatibility split built on two
well-defined rule tiers:

**1. Storage Validity — Tier A Universal Wire Invariants (enforced on every
decode and ingest on any OS):**
Every `TreeEntry.name` MUST satisfy:

1. Non-empty (`name.len() > 0`).
2. Valid UTF-8 (enforced by `String` encoding).
3. Not `"."` and not `".."`.
4. Contains no `'/'` (`0x2F`), no `'\\'` (`0x5C`), and no NUL (`0x00`).
5. Strictly greater in raw UTF-8 byte order than the preceding sibling entry
   (forbidding duplicates).

Any `Tree` satisfying Tier A is universally storable in `~/.loom/store` on
Linux, macOS, and Windows alike—because chunks are addressed by BLAKE3 hex and
directory entries live inside SQLite rather than as host filenames. This lets
macOS and Windows developers cache, inspect, and forward Linux OCI layers or
cross-compilation sysroots without artificial ingest failures.

**Tier B Portability Facts (computed deterministically over `Tree` entries):**
A tree that is universally valid at Tier A may carry filenames that cannot be
projected onto every OS or filesystem volume:

- **Windows reserved device names:** Case-insensitive matches for `CON`, `PRN`,
  `AUX`, `NUL`, `COM1`–`COM9`, and `LPT1`–`LPT9`, whether bare or followed by
  any dot-extension (e.g., `con.txt`, `NUL.tar.gz`).
- **Windows forbidden characters and suffixes:** Characters `<`, `>`, `:`, `"`,
  `|`, `?`, `*`, ASCII control characters `0x00..=0x1F`, or names ending with
  an ASCII space (`' '`) or period (`'.'`).
- **Case-insensitive sibling collisions:** Distinct UTF-8 names in the same
  `Tree` that collide under ASCII/Unicode case folding (e.g., `Makefile` and
  `makefile` on default APFS, NTFS, or ReFS).
- **Unicode normalization collisions:** Distinct UTF-8 byte sequences in the
  same `Tree` that collide under filesystem Unicode normalization (e.g., NFC
  `caf\u{00E9}` vs. NFD `cafe\u{0301}` on macOS APFS/HFS+).

Loom enforces Tier B facts at two distinct lifecycle checkpoints rather than
blocking storage:

**2. Declared Target Compatibility (`loom lock`, [RFC 0004](0004-declarative-recipes-and-retention.md)):**
Recipes in `loom.toml` support `platforms = ["linux", "macos", "windows"]`
(defaulting to all three when omitted). During `loom lock`, Loom computes Tier
B portability facts across every `Tree` entry, fails fast during recipe
authoring if the artifact violates any declared platform, and records the
computed portability facts in `loom.lock`.

**3. Target-Volume Projection (`loom checkout`, [RFC 0002](0002-local-store-and-materialization.md)):**
Before mutating any target directory during `loom checkout`, Loom validates the
requested subtree fail-closed against the *actual* destination filesystem and
volume—honoring case-sensitive APFS volumes or NTFS per-directory case
sensitivity where present, and permitting clean subtrees (such as
`linux-sdk:/usr/bin`) to check out on macOS or Windows even when an untouched
sibling directory in the full root contains platform-incompatible names.

#### Symlink Invariants

Because a single `Tree` object can appear at different depths—or be checked out
directly as a subtree root via `<ref>[:<subpath>]`—symlink validation has two
distinct layers:

1. **Wire-level (context-free, enforced on every `Tree` decode):**
   - `target` MUST be non-empty and valid UTF-8.
   - `target` MUST NOT contain NUL (`0x00`).
   - `target` MUST use POSIX `'/'` separators exclusively and MUST NOT contain
     `'\\'` (`0x5C`) anywhere on the wire (Windows checkouts translate `'/'` to
     `'\\'` at projection time if symlink creation is supported on the target
     volume).
   - `target` MUST be a relative path: it MUST NOT start with `'/'`, and MUST
     NOT start with a Windows drive designator (ASCII letter followed by `':'`,
     e.g., `C:foo` or `C:/foo`).
2. **Root-relative tree-resolved escape check (context-sensitive, enforced at
   ingest and at projection relative to the projected root):**
   - A purely lexical check per symlink in isolation is insufficient: a tree
     containing `a/b/up -> ../..` (lexically depth `2 -> 0`, valid alone) and
     `a/b/escape -> up/../../etc/passwd` (lexically `2 -> 3 -> 1`, valid alone)
     resolves on the host OS to `../../etc/passwd`, escaping two levels above
     the projected root.
   - Therefore, during ingest (`loom ingest` / `loom lock`) and projection
     (`loom checkout`), Loom validates every symlink by **resolving
     intermediate symlink components within the projected `Tree`**:
     - Start from the symlink's parent directory path relative to the projected
       root (e.g., `[]` at the root, `["a", "b"]` for `a/b/escape`).
     - Walk the `'/'`-separated components of `target` left to right:
       - Ignore empty and `"."` components (preserving real-world relative
         targets such as `./clang` on the wire without silent rewriting).
       - For `".."`, pop one segment from the current path stack; if the stack
         is already empty (`depth < 0` at **any** intermediate or final step),
         fail closed immediately as a root escape.
       - For an ordinary component `seg`, push `seg` onto the path stack and
         look up the resulting path inside the projected `Tree`. If it resolves
         to another `Symlink(next_target)`, increment a per-resolution hop
         counter, enforce a bounded hop limit (e.g., 40 hops) and cycle
         detection over active symlink expansions, and expand `next_target`
         relative to that intermediate symlink's parent directory before
         continuing with the remaining components of the original `target`.
         Fail closed on any cycle, hop-limit overflow, or post-resolution root
         escape.
       - If the path resolves to a `Directory` or `File`, continue; if a
         component does not exist in the projected `Tree` (a dangling relative
         target, such as a symlink to a build-generated sibling), continue
         lexically over the remaining components while still enforcing
         `depth >= 0` at every step.
   - This tree-resolved check pairs with
     [RFC 0002](0002-local-store-and-materialization.md)'s strict no-follow
     (`O_NOFOLLOW`) checkout invariant so materialized writes never traverse
     symlinks.
3. **No bare single-symlink checkout:** If `<ref>[:<subpath>]` resolves
   directly to a bare `Symlink` entry (rather than a `Directory` or `File`),
   `loom checkout` MUST fail closed because a bare symlink has no enclosing
   checkout root against which containment can be enforced.
4. **Windows `CreateSymbolicLinkW` kind and target safety:** On Windows,
   `CreateSymbolicLinkW` requires selecting file vs. directory symlink mode
   (`SYMBOLIC_LINK_FLAG_DIRECTORY`). Windows checkouts resolve each symlink
   target within the projected `Tree` to distinguish `Directory` from `File`
   targets (failing closed on dangling targets where Win32 cannot safely create
   an untyped symlink), translate `'/'` to `'\\'`, and validate target path
   segments against Windows reserved device names and NTFS ADS (`:`); full
   Windows projection rules are owned by
   [RFC 0002](0002-local-store-and-materialization.md).

### 7. Behavioral Decode Error Guarantees

Decoders MUST fail closed and distinguish four classes of wire failure so
storage corruption, format version skew, and hostile inputs are never conflated:

1. **Framing and version mismatch:** Invalid `LOOM` magic, unsupported wire
   `version`, unknown or unexpected object `kind`, premature EOF, trailing
   bytes after the final field, or length/count values exceeding remaining
   bytes or anti-DoS decode bounds.
2. **Entry and path invalidity (`Tree`):** Invalid UTF-8, Tier A entry-name
   violations, non-strictly-sorted or duplicate sibling names, unknown entry
   tags, `executable` values outside `{0, 1}`, invalid wire symlink targets, or
   `Tree` nesting exceeding the configured depth limit.
3. **Chunk layout inconsistency (`ChunkMap`):** Empty files with non-zero
   `chunk_count` or a digest not equal to `BLAKE3(b"")`, non-empty files with
   zero chunks, zero-length `ChunkEntry` values, `u64` length-sum overflow or
   mismatch against `size`, or single-chunk `ChunkMap`s whose chunk digest does
   not equal `file_digest`.
4. **Projection and resolution rejections:** Symlink root escapes, symlink
   cycles or hop-limit overflow, invalid `<ref>[:<subpath>]` syntax, missing
   subpaths, or `<ref>[:<subpath>]` traversing an intermediate non-directory or
   resolving directly to a bare `Symlink` on checkout.

### 8. Forward Seam for Richer Profiles (Without Altering v1 Identity)

The 6-byte `LOOM` v1 header reserves `kind = 3..=255` for future canonical
object types while freezing `kind = 1` (`Tree`) and `kind = 2` (`ChunkMap`).

This seam is intentionally designed for workloads whose semantics cannot fit
inside portable `Tree` v1—most notably future **OCI / Docker layer
compatibility**. An OCI image layer is not a flattened portable directory: it
is a tar *changeset* containing whiteout markers (`.wh.<name>`, `.wh..wh..opq`),
full POSIX `uid`/`gid`/mode/timestamps/xattrs/hardlinks/device nodes, and
cryptographic commitments to both the compressed layer blob digest and the
uncompressed tar byte stream (`DiffID`). Attempting to bolt optional OCI fields
onto `Tree` (`kind = 1`) would complicate every portable artifact and still
fail to preserve exact `DiffID` tar-header byte layouts (USTAR vs. PAX headers,
entry ordering, padding).

Instead, a future RFC can introduce a dedicated canonical object kind (for
example, an OCI tar-changeset recipe object at `kind = 3`) that records exact
tar framing, whiteouts, and POSIX metadata while referencing the **exact same**
`ChunkMap`s (`kind = 2`) and raw chunks for file payloads. Portable artifacts
and OCI layers then share byte-level deduplication in the same chunk store
without changing a single byte of v1 `Tree` encoding or identity.

## Drawbacks

1. **Two-step indirection and snapshot `map_digest` pinning.** Separating
   `Tree` from `ChunkMap` means a root `TreeDigest` alone does not tell local
   garbage collection which `ChunkMap`s (and therefore which chunks) belong to
   a snapshot when multiple profiles coexist. [RFC 0002](0002-local-store-and-materialization.md)
   must persist pinned `map_digest` selections per snapshot in the SQLite
   catalog and in Tier 1 `snapshots/<id>.meta` disaster-recovery exports.
2. **Double hashing on multi-chunk files.** Computing both `file_digest` and
   per-chunk `chunk_digest`s hashes every byte of a multi-chunk file twice
   (once in the whole-file hasher and once per chunk). BLAKE3's SIMD throughput
   (multiple GiB/s per core) makes this small relative to disk I/O and FastCDC
   scanning, and single-chunk files (`<= min_size`) avoid double hashing
   entirely because `file_digest == chunk_digest`.
3. **Lossy metadata for non-portable workloads.** Dropping `mtime`, `uid`/`gid`,
   fine-grained Unix modes, ACLs, xattrs, and hardlink identity means `Tree` v1
   is unsuitable for verbatim OS backups or lossless OCI layer mirroring;
   [RFC 0003](0003-sync-and-crash-recovery.md) must reject live directories
   carrying Class 2/Class 3 unsupported metadata unless explicitly opted out,
   and OCI layers require a future object kind.
4. **Hand-written codec maintenance.** Owning a custom binary format requires
   writing and fuzzing a dedicated encoder/decoder (~100 lines of Rust) and
   maintaining cross-platform golden byte vectors instead of deriving `serde`.
5. **Strict failure on hostile filenames.** Refusing to silently normalize
   Unicode or rewrite Windows-reserved names prioritizes integrity and
   determinism over "best-effort" extraction: while any valid UTF-8 tree stores
   cleanly at Tier A, messy legacy archives fail fast under `loom lock` for
   incompatible declared `platforms` and fail closed on `loom checkout` unless
   projected as a clean subtree or onto a compatible volume.

## Rationale and Alternatives

### Fixed Binary Grammar vs. `bincode`, DAG-CBOR, or Protobuf

- **`bincode` (rejected):** `bincode` is a Rust-internal serialization library,
  not a cross-language canonical wire format. Encoding changes across major
  versions (`bincode` 1.x vs. 2.x fixint/varint defaults), `serde` attribute or
  enum-variant edits silently mutate content digests, and standard types such
  as `PathBuf` serialize differently across Unix and Windows.
- **DAG-CBOR (steelmanned and rejected for v1):** DAG-CBOR (from IPLD/IPFS) is
  a genuine, battle-tested canonical format with multi-language libraries and
  self-describing maps. However, strict canonical DAG-CBOR carries nontrivial
  decoder subtleties (minimal-width integer checks, map-key sorting rules that
  differ between RFC 8949 and legacy CBOR, float/NaN bans, CID tag handling)
  and pays wire overhead for field names on every directory entry. Loom v1 has
  exactly two fixed-schema objects (`Tree` and `ChunkMap`); a hand-written
  binary grammar has zero ambiguity, trivial cross-language verifiability,
  direct binary search over entries, and a tiny fuzzing surface.
- **Protocol Buffers (rejected):** Protobuf is explicitly non-canonical
  (field reordering, default omission, unknown fields, packed vs. unpacked
  repeated fields) and requires a brittle custom canonicalizer to serve as a
  content-addressing substrate.

### Per-Directory Merkle `Tree` vs. Monolithic `Manifest`

A monolithic manifest (as in the earlier Loom prototype) is simpler for tiny
flat artifacts and requires only one catalog lookup per checkout. It loses
badly on Loom's actual target workloads—multi-gigabyte toolchains, SDKs, and
asset trees:

- Subtree checkout (`loom checkout <ref>:/bin ./out`) cannot skip untouched
  siblings in a monolithic manifest without adding a separate sidecar index.
- Structural subtree deduplication disappears: bumping a single file inside
  `bin/` duplicates metadata for 18,000 unchanged headers in `include/` across
  every version and every future R2 remote sync.
- Per-directory `Tree` objects keep individual metadata records small and
  bounded in memory while giving O(depth) subtree resolution natively.

### Why `created_at` Does Not Belong in `Tree`

Embedding `created_at` inside a content-addressed manifest turns a
deterministic artifact hash into a random nonce: re-ingesting the exact same
tarball in CI produces a new hash on every run, defeating deduplication of
metadata objects and making `loom.lock` verification impossible. Creation
timestamps, user tags, and recipe provenance are mutable or local operational
metadata; they belong in the local catalog / snapshot records
([RFC 0002](0002-local-store-and-materialization.md)) and lockfiles
([RFC 0004](0004-declarative-recipes-and-retention.md)), never inside the
canonical `Tree`.

### Why `file_digest` Must Be Decoupled from Chunking Profile

An appealing alternative (used by IPFS UnixFS and Bup) is to hash the chunk
list directly—having `Tree` reference `map_digest` instead of `file_digest`.
That simplifies local snapshot bookkeeping because one root `TreeDigest`
transitively pins every chunk without a separate `map_digest` pinning table.

Loom rejects that coupling because `ax:logical-identity-over-physical-layout` is
a constitutional invariant. Chunking is an evolving physical optimization:
today's general-purpose FastCDC v2020 profile will eventually sit alongside
format-aware chunkers (ELF/Mach-O/PE, uncompressed archives, database pages).
If chunking parameters leak into `TreeDigest`, every chunker upgrade either
splits the ecosystem into incompatible digests for identical files or freezes
Loom onto its first chunker forever. Decoupling `Tree` (`file_digest`) from
`ChunkMap` (`map_digest`) keeps logical identity permanent while isolating
chunking choices to local snapshots and physical storage.

### `profile_id: u32` Registry vs. Self-Describing FastCDC Parameter Tuple

A plausible alternative to `profile_id: u32` is embedding a self-describing
22-byte FastCDC parameter tuple `(algorithm: u8, norm_level: u8, seed: u64,
min: u32, avg: u32, max: u32)` directly inside `ChunkMap`. That eliminates
out-of-band registry lookup when comparing two FastCDC variants.

We settled on a compact 4-byte `profile_id: u32` backed by an append-only
profile registry for three reasons:

1. **No wire union for non-FastCDC chunkers.** Future format-aware chunkers
   (ELF/Mach-O/PE section chunkers, archive-aware chunkers, or database page
   chunkers) do not share FastCDC's `(norm_level, seed, min, avg, max)` tuple.
   Encoding FastCDC parameters inline would force a tagged wire union inside
   `ChunkMap` the moment the second chunker family arrives.
2. **Reconstruction never needs the chunker.** Verifying or checking out a
   `ChunkMap` checks chunk lengths, chunk digests, and whole-file `file_digest`
   directly; it never re-runs the chunking algorithm, so out-of-band registry
   entries impose zero coupling on readers.
3. **Wire compactness.** Saving 22 bytes per `ChunkMap` avoids unnecessary
   metadata overhead across stores holding hundreds of thousands of small files.

### Bundler/Cargo-Style Platform Compatibility Split vs. Eager Ingest-Time Rejection

Two simpler alternatives were considered for Tier B filename portability
(Windows reserved names, forbidden characters, case collisions, NFC/NFD
collisions):

- **Eager ingest-time rejection (rejected):** Rejecting Tier B violations
  whenever any `Tree` is created would guarantee that every stored `Tree` can
  check out anywhere, but it would make Loom unusable on macOS and Windows for
  real Linux OCI layers, Linux kernel headers, and cross-compilation sysroots
  that legitimately contain case-colliding siblings or files like `aux.c`.
- **Checkout-only enforcement (insufficient alone):** Checking Tier B only
  during `loom checkout` preserves universal storage, but lets a Linux author
  publish a cross-platform `loom.toml` recipe whose lockfile breaks Windows or
  macOS teammates only when they finally run `loom checkout`.

Separating **storage validity** (Tier A UTF-8 `Tree` universally storable on
any OS), **declared target compatibility** (`loom lock` validating Tier B facts
against `platforms` in `loom.toml` and recording portability facts in
`loom.lock`), and **target-volume projection** (`loom checkout` checking the
actual destination filesystem fail-closed, including clean subtree checkouts
like `linux-sdk:/usr/bin`) solves both problems simultaneously—mirroring how
Bundler and Cargo record platform constraints in lockfiles without blocking
cross-platform resolution.

### POSIX `'/'` Wire Symlinks, Tree-Resolved Escape Checks, and `<ref>[:<subpath>]` Grammar

- **POSIX `'/'` separators on the wire:** Forbidding `'\\'` in canonical wire
  symlink targets eliminates cross-platform ambiguity without silently
  rewriting targets on Unix; Windows checkouts resolve target kind against the
  projected `Tree` and translate `'/'` to `'\\'` at projection time (per
  [RFC 0002](0002-local-store-and-materialization.md)).
- **Tree-resolved escape checking + no-follow checkout (over purely lexical
  checking):** Purely lexical validation on each symlink in isolation misses
  chained escapes such as `a/b/up -> ../..` paired with
  `a/b/escape -> up/../../etc/passwd`, where each link stays at `depth >= 0`
  individually yet resolves outside the projected root. Resolving intermediate
  symlink components within the projected `Tree` (with cycle detection and a
  bounded hop limit) closes symlink-chain escapes for both full roots and
  arbitrary `<ref>[:<subpath>]` projections, and pairs with
  [RFC 0002](0002-local-store-and-materialization.md)'s `O_NOFOLLOW` checkout
  guarantee and bare single-symlink rejection.
- **Unified identifier rules and prefix-aware `<ref>[:<subpath>]` parsing:**
  Forbidding `:`, 64-hex lookalikes, `snap_*`, and reserved prefixes
  (`blake3`, `b3`, `pin`, `lock`) in pin/tag names and `loom.toml` artifact
  names allows canonical `blake3:<64-hex>` digests and explicit `pin:` /
  `lock:` disambiguators to coexist with `:<subpath>` without quoting or
  escaping—consuming reserved prefixes up to the second `:` while splitting
  bare names on the first `:`, and treating `ref:/subpath` and `ref:subpath`
  equivalently.

### Plain `BLAKE3(framed_bytes)` vs. BLAKE3 `derive_key` Domain Separation

Loom could have used BLAKE3's keyed `derive_key` mode with distinct context
strings (`"loom v1 tree"`, `"loom v1 chunkmap"`, `"loom v1 file"`, `"loom v1
chunk"`). Doing so would make even a contrived user file containing literal
`LOOM\x01\x01...` bytes hash differently from the corresponding `Tree`. We
chose plain `BLAKE3(raw_bytes)` for files/chunks and `BLAKE3(framed_bytes)` for
metadata objects because:

1. `FileDigest == ChunkDigest` for single-chunk files, eliminating a second
   pass over every small file during ingest;
2. Any checked-out file, raw chunk, or exported wire object can be verified
   directly with standard `b3sum` without Loom-specific domain strings; and
3. Typed Rust newtypes and separate storage namespaces ([RFC 0002](0002-local-store-and-materialization.md))
   already prevent payload/metadata confusion completely.

### Doing Nothing

Keeping the earlier `bincode` `Manifest` prototype would bake non-reproducible
timestamps, chunker-coupled identities, and full-manifest subtree reads into
Loom's initial v1 storage before a single line of production code ships—forcing
a breaking `v2` store migration as soon as lockfiles, subtree checkouts, or
alternative chunkers arrive.

## Prior Art

- **Git tree objects:** Demonstrated at global scale that per-directory Merkle
  trees with minimal portable metadata (entry name, executable bit, relative
  symlink, whole-file hash) are sufficient for cross-platform software
  distribution without `mtime` or `uid`/`gid`. Loom adopts Git's logical model
  while fixing its large-binary weakness via separate `ChunkMap` objects,
  upgrading to BLAKE3, enforcing strict UTF-8, and sorting entries by raw name
  bytes without Git's trailing-`'/'` directory sorting quirk.
- **Nix NAR (Nix Archive):** Uses a minimal, deterministic, canonical binary
  grammar over sorted entries, executable flags, and symlinks with zero
  timestamps or ownership. NAR serializes an entire tree as one linear byte
  stream; Loom replaces the linear stream with per-directory Merkle `Tree`
  objects to gain structural subtree deduplication and O(depth) subtree
  addressing.
- **Bazel Remote Execution API (REAPI):** Models build outputs as content-
  addressed `Directory` Merkle trees referencing whole-file `(digest, size)`
  nodes and `is_executable`, validating per-directory Merkle identity for
  large toolchain and build artifacts.
- **Casync / Desync / Restic / Borg:** Separate content-defined chunk stores
  from chunk-index manifests (`.caidx` / `.caibx`). Loom builds on this split
  by introducing an explicit logical `Tree` layer above `ChunkMap` so artifact
  identity survives chunker evolution.
- **IPFS UnixFS / IPLD:** Showed both the power of content-addressed Merkle
  DAGs and the practical pain of coupling logical CIDs to chunker parameters
  (changing `--chunker` or `--raw-leaves` changes the CID of identical bytes),
  directly motivating Loom's decoupling.

## Unresolved Questions

### Before Stage 2 (Design Steering — Load-Bearing for Freezing v1)

None remaining. The Stage 1 wire-format design questions—`profile_id: u32`
append-only registry encoding, canonical `blake3:<64-lowercase-hex>` digests
and `snap_<26-UPPERCASE-ULID>` snapshot IDs, unified identifier rules and
prefix-aware `<ref>[:<subpath>]` parsing, the frozen `mode & 0o100 != 0`
executable-bit rule, the three-stage Bundler/Cargo-style platform compatibility
split, and POSIX `'/'`-only wire symlink targets with tree-resolved escape
checks—are settled and promoted into the Reference-Level Explanation and
Rationale above.

### During Stage 2 (Required Before Stage 3 `available`)

- **Gate 1 — Final frozen `(min, avg, max)` bounds for `profile_id = 1`:**
  Determined by the Stage 2 empirical benchmark suite
  ([RFC 0002](0002-local-store-and-materialization.md) §6) across
  `64/256/1024`, `128/512/2048`, and `256/1024/4096` KiB (safe to defer into
  Stage 2 because `Tree` logical identity is decoupled from `profile_id`).
- Exact anti-DoS decode caps (maximum single-object byte size, maximum
  `entry_count` / `chunk_count`, maximum `Tree` nesting depth, and final
  symlink-resolution hop limit if tuned from the default 40).
- Exact PRNG seed and fixture format for the cross-platform FastCDC v2020
  golden boundary test vectors.

### In Stage 3 (Real-Use Observation)

- How frequently real-world developer toolchains and asset bundles trigger Tier
  B case or NFC/NFD collisions across mixed Linux/macOS/Windows teams, and
  whether recipe authoring needs finer-grained per-subtree platform annotations
  beyond `loom.toml`'s artifact-level `platforms` declaration.
- Whether format-specific chunking profiles (`profile_id >= 2`, e.g., ELF,
  Mach-O, PE, or archive-aware chunkers) deliver enough deduplication gain in
  production workloads to justify maintaining multiple active profiles.

## Future Possibilities

- **Remote publish and sync manifests (`kind >= 3`):** R2 and Cargo-like
  registry backends will export individual canonical `Tree` and `ChunkMap`
  objects alongside raw chunks, publishing a small signed or content-addressed
  root + map-selection manifest last (never uploading SQLite).
- **OCI / Docker layer changeset objects (`kind >= 3`):** A dedicated object
  kind preserving tar header framing, whiteouts, POSIX metadata, and `DiffID`
  commitments while reusing the same `ChunkMap`s and chunk store as portable
  trees.
- **Format-aware `ChunkProfile`s (`profile_id >= 2`):** Specialized chunkers
  for executable sections, game assets, or database pages that improve byte
  deduplication without altering any `TreeDigest` or `loom.lock`.
- **Derived offset indexes for userspace VFS:** Mounting the same `Tree` and
  `ChunkMap` objects with locally derived prefix-sum offset indexes to serve
  O(log N) byte-range reads without adding redundant offsets to the canonical
  wire format.
- **Wire format `version = 2`:** If Loom ever adopts a new hash primitive or
  wider structural fields, the `version: u8` header byte provides a clean
  upgrade path while `v1` decoders fail closed.

