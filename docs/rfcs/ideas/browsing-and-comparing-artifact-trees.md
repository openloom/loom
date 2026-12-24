---
stage: idea
axioms:
  - logical-identity-over-physical-layout
  - inspection-preserves-state
  - shared-legible-truth
---

# RFC: Browsing and Comparing Artifact Trees

## Summary

Add read-only tree inspection and comparison commands — `loom inspect <ref>`,
`loom ls <ref>[:<subpath>]`, `loom diff <refA> <refB>`, and `loom config
check|schema` — so developers, editors, and agents can examine stored artifacts
and understand what changed between versions without materializing files to
disk.

## Motivation

Today, you cannot list the files inside a pinned snapshot or locked artifact,
verify its portability flags, or see what changed between `pin:sdk-prev` and
`lock:sdk` without checking out full working copies onto disk. Because Loom
already stores canonical per-directory Merkle `Tree` objects and `ChunkMap`
chunk lists in `catalog.sqlite`, answering these questions read-only is fast
and exact: identical subdirectory digests can be folded without even decoding
unchanged subtrees, and changed binaries can report both changed file bytes
and actual new chunk bytes.

## Rough Direction

- **`loom inspect <ref>`:** Show resolved identity (snapshot ID, tree digest,
  pin/lockfile provenance, declared platforms & portability facts, entry
  counts, logical vs. stored chunk bytes). If a `loom.lock` artifact is not
  cached locally, report what is knowable from `loom.lock` and suggest
  `loom fetch` without fetching implicitly.
- **`loom ls <ref>[:<subpath>]`:** Walk only the requested directory/subtree
  and list files, sizes, executable bits, directories, and symlink targets.
- **`loom diff <refA> <refB>`:** Merkle-folded tree comparison skipping
  identical directory digests, separating content changes from executable-bit
  and symlink-target changes, and reporting changed-file bytes alongside new
  FastCDC chunk bytes (plus optional per-chunk offset/reuse detail for
  binaries).
- **`loom config check` / `loom config schema`:** Validate `loom.toml` offline
  and emit its canonical JSON Schema so editors (VS Code `loom.toml` authoring
  with step-by-step transform preview and colliding-filename diagnostics) and
  agents never have to reimplement Loom's manifest schema.

## Explicit Boundary

- Never implicitly fetch remote sources, unpack archives, or ingest live
  directories during inspection.
- No FUSE mounts, virtual writable filesystems, or general file manager.
- Comparing a stored tree against a live working directory raises separate
  quiescence/metadata questions and is explicitly deferred to a follow-up once
  stored-tree `diff` is solid.

## Unresolved Questions

- How should editors and browser readers address a specific path inside a
  stored tree (reusing `<ref>[:<subpath>]` or a URI scheme)?
- Should `loom diff` support text-file line diffs when chunk blobs are local,
  or return structural + chunk-reuse diffs by default with an opt-in `--patch`?
- How much step-by-step transform preview (`untar` -> `strip_prefix` ->
  `subpath`) belongs in a Loom CLI subcommand vs. an editor-only wrapper over
  Loom's library API?

