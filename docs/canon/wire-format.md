# Wire Format and Per-Directory Merkle Identity

*Authoritative present-tense reference for Loom's canonical `v1` wire format
(originating in [RFC 0001](../rfcs/0001-wire-format-and-merkle-identity.md),
implemented in `src/wire.rs` and `src/chunker.rs`).*

## Logical Identity vs. Physical Layout

Loom decouples logical artifact identity (`Tree`) from physical chunking
(`ChunkMap`). A `Tree` references whole-file BLAKE3 digests (`FileDigest`) and
child `Tree` digests (`TreeDigest`). Changing chunking parameters or adding a
new `profile_id` never alters any `TreeDigest` or `loom.lock` output commitment.

## Typed BLAKE3 Digests and Identifiers

| Role | Type | Computation |
| --- | --- | --- |
| Whole file payload | `FileDigest` | `BLAKE3(file_raw_bytes)` (`EMPTY = blake3:af1349b9...`) |
| Individual chunk payload | `ChunkDigest` | `BLAKE3(chunk_raw_bytes)` |
| Directory tree object | `TreeDigest` | `BLAKE3(LOOM\x01\x01 || tree_body)` |
| File chunk map object | `MapDigest` | `BLAKE3(LOOM\x01\x02 || map_body)` |

- **Canonical textual digest:** `blake3:<64-lowercase-hex>` everywhere Loom
  emits digests (`loom.lock`, `.loom-journal`, CLI output). CLI input also
  accepts `b3:<hex>`, bare `<64-hex>`, and unambiguous hex prefixes (`>= 8`
  chars), case-insensitively.
- **Canonical snapshot ID:** `snap_<26-UPPERCASE-ULID>`
  (`^snap_[0-9A-HJKMNP-TV-Z]{26}$`).
- **Unified identifier grammar (pin names & `loom.toml` artifact names):**
  `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`, forbidding 64-character hex strings
  (case-insensitive), reserved prefixes (`blake3`, `b3`, `pin`, `lock`), and
  `snap_*`.
- **Prefix-aware `<ref>[:<subpath>]` parser:** Inputs starting with `blake3:`,
  `b3:`, `pin:`, or `lock:` consume the prefix and token up to the *next* `:`
  (if any); unprefixed inputs split on the *first* `:`. `ref:/subpath` and
  `ref:subpath` normalize identically; empty subpaths (`ref:`), `.`, `..`, `\`,
  NUL, and empty segments (`//`) are rejected.

## Canonical Binary Grammar (`LOOM` v1)

All integers are unsigned little-endian; strings are `u32` byte-length-prefixed
UTF-8; decoders reject unknown versions/kinds, out-of-order entries, invalid
flags, overflowed sums, objects exceeding `64 MiB`, and any trailing bytes.

- **Header (6 bytes):** `b"LOOM"` + `version: u8 = 1` + `kind: u8` (`1 = Tree`,
  `2 = ChunkMap`).
- **`Tree` (`kind = 1`):** `entry_count: u32`, followed by entries **strictly
  sorted by raw UTF-8 name bytes** (enforcing canonical order and uniqueness):
  - `name: String` (Tier A valid: non-empty, valid UTF-8, `<= 4096 B`, not `.`
    or `..`, no `/`, `\`, or NUL)
  - `tag: u8`:
    - `1` (Directory): `tree_digest: [u8; 32]`
    - `2` (File): `executable: u8` (`0` or `1`, derived via `(mode & 0o100) != 0`),
      `size: u64`, `file_digest: [u8; 32]` (`size == 0` requires `FileDigest::EMPTY`)
    - `3` (Symlink): `target: String` (non-empty relative POSIX `/` target, no
      leading `/`, no `\`, no NUL, no Windows drive prefix)
  - Canonical empty `Tree`: `4c4f4f4d010100000000` ->
    `blake3:5ed249c62c8516083fa0070bec7109ef4f9ea99ac8cc77d2ca39d602215a5f89`.
- **`ChunkMap` (`kind = 2`):** `file_digest: [u8; 32]`, `size: u64`,
  `profile_id: u32` (`> 0`), `chunk_count: u32`, followed by
  `(length: u32, chunk_digest: [u8; 32])` entries with every `length > 0`,
  checked sum equal to `size`, and `chunks[0].chunk_digest == file_digest` when
  `chunk_count == 1`. Empty files (`size == 0`) have canonical 54-byte wire
  `ChunkMap` (`blake3:6da0e27b...` for `profile_id = 1`) and are exempt from
  requiring a catalog `ChunkMap` or `snapshot_maps` row.

## Frozen `ChunkProfile` Registry

| `profile_id` | Algorithm & Parameters | Status |
| --- | --- | --- |
| `0` | Reserved | Forbidden |
| `1` | FastCDC v2020 (`min = 128 KiB`, `avg = 512 KiB`, `max = 2048 KiB`, `normalization = 1`, `seed = 0`, per-file state reset) | **Active default** (empirically confirmed by Stage 2 Gate 1) |

## Symlink Containment and Portability Layers

- **In-tree symlink containment:** Both ingest and checkout resolve intermediate
  symlink components inside the projected `Tree` (hop cap `40`, active-chain
  cycle detection permitting valid non-cyclic re-entry such as
  `dir_link/../dir_link/file`) and refuse cycles or any step escaping above
  root depth `0`. Bare single-symlink checkout (`<ref>:path/to/symlink`) is
  refused because a symlink needs its enclosing directory root to resolve.
- **Three-stage portability model:**
  1. *Storage validity (Tier A):* Any valid UTF-8 POSIX `Tree` is storable on
     any OS.
  2. *Declared target compatibility (`loom lock`):* `loom.toml` `platforms`
     checks Windows-invalid names, case collisions, and Unicode NFC/NFD
     collisions (including combined case+NFC collisions) during authoring.
  3. *Target-volume projection (`loom checkout`):* Probes the actual destination
     staging directory for case- and normalization-insensitivity and refuses
     colliding entries before writing files.
