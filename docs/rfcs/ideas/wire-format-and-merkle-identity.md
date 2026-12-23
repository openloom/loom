---
stage: idea
axioms:
  - ax:logical-identity-over-physical-layout
  - ax:portability-and-reality-first
---

# RFC: Canonical Wire Format and Per-Directory Merkle Identity

## Summary

Define Loom's canonical `v1` binary wire format for per-directory Merkle `Tree`
objects and separately content-addressed `ChunkMap` objects, decoupling logical
artifact identity from chunking strategy, timestamps, and local storage layout.

## Motivation

An earlier Loom design hashed a monolithic `Manifest` containing `created_at`
and embedded `Vec<ChunkRef>` lists serialized via `bincode`. That breaks
content-addressing across repeated ingests, forces a full manifest parse even
when materializing a single subdirectory, and ties artifact identity to a single
chunking algorithm—making future file-type-specific chunkers break existing pins
and lockfiles.

## Rough Direction

- **Small, fixed binary grammar (`v1`):** Header `b"LOOM"` + `version: u8 = 1` +
  `kind: u8` (`1 = Tree`, `2 = ChunkMap`), unsigned little-endian integers, raw
  32-byte BLAKE3 digests, `u32` byte-length-prefixed UTF-8 strings, no trailing
  bytes. Typed framing separates metadata hashes from raw file/chunk hashes.
- **Per-directory Merkle `Tree` (`kind = 1`):** Strictly sorted by raw UTF-8
  name bytes, referencing child `Directory(tree_digest)`, `File(executable,
  size, file_digest)`, or `Symlink(relative_target)`. Enables subtree checkout
  (`loom checkout <ref>:/bin ./out`) without reading untouched siblings and
  structural subtree dedup across versions.
- **Separate `ChunkMap` (`kind = 2`):** Maps `(file_digest, size, profile_id)`
  to ordered `(length: u32, chunk_digest: [u8; 32])` entries with checked sums
  and positive lengths (`0` entries for empty files). `(file_digest, profile_id)`
  is a lookup key; snapshots pin exact `map_digest` selections so GC and
  verification are unambiguous when multiple profiles exist.
- **Portable metadata profile:** Explicitly excludes inode identity, `mtime`,
  and host-specific attributes from v1 portable tree identity; rejects
  ambiguous/unrepresentable names and never normalizes silently.

## Unresolved Questions

- **Before Stage 2:** Exact rules for cross-platform path validation (Windows
  reserved names, case/Unicode normalization collisions on target volumes,
  symlink target constraints).
- **Before Stage 2:** Should `profile_id` be a compact integer registry or a
  self-describing parameter tuple (`algorithm, norm_level, seed, min, avg, max`)?
- **For Future Extensions:** How richer profiles (e.g., OCI layer changesets
  preserving whiteouts, uid/gid, xattrs, and `DiffID` tar bytes) layer alongside
  the portable `Tree` format without polluting v1 identity.

