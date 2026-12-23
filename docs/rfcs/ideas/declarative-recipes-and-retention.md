---
stage: idea
axioms:
  - ax:logical-identity-over-physical-layout
  - ax:explicit-durability-boundaries
---

# RFC: Declarative Recipes, Archive Adapters, and Retention GC

## Summary

Define `loom.toml` / `loom.lock` declarative artifact recipes, decoupled remote
acquisition and archive-unpacking adapters (`HTTPS`, raw binary, `TAR`, `ZIP`),
and two-tier retention / auto-collection GC that evicts reconstructible caches
without ever silently deleting durable local snapshots.

## Motivation

Loom's original vision requires both (1) fetching arbitrary remote binaries and
archives declaratively so `~/.loom/store` can be wiped and rebuilt from scratch,
and (2) usage-based collection so the store does not accrete forever. Those two
properties only stay safe together when Loom distinguishes **reconstructible
recipe caches** (which can be evicted under a size/LRU budget) from **durable
local snapshots** (which may exist nowhere else).

## Rough Direction

- **Decoupled acquisition & interpretation:** Separate byte acquisition (local
  file, `ureq` HTTPS with size/hash verification) from archive decoding
  (`raw`, `tar` + `gzip`/`zstd`, `zip`), feeding a single fallible visitor /
  bounded-reader ingest pipeline. Static dispatch is fine; adapters do not need
  unnecessary trait objects.
- **Declarative recipes & lockfiles outside the store:**
  - `loom.toml` (TOML 1.0): source URL, ordered normalized transforms (e.g.,
    decompress, unpack, `strip_prefix`), optional subpath projection.
  - `loom.lock` (generated TOML 1.0): schema version, immutable source digest &
    size, adapter/transform versions, verified output `tree_digest` (local
    chunking profile excluded).
- **Archive trust boundaries:** Enforce strict limits against path traversal,
  absolute paths, escaping symlinks, duplicate archive entries, unsupported
  entry types, and decompression/expansion bombs before committing any tree.
- **Two-tier retention & GC (`loom gc [--dry-run]`):**
  - GC walks `durable_snapshots ∪ tags ∪ in_flight_ops ∪ within_budget_cache`
    through `root -> Tree -> subtree -> File -> pinned ChunkMap -> chunks`.
  - Reconstructible cache entries track Loom operation recency (batched after
    reads) and can be auto-collected under budget; shared chunks referenced by
    any durable root are preserved.
  - Durable local snapshots require explicit `loom forget` / `loom rm` before
    becoming eligible for GC.

## Unresolved Questions

- **Before Stage 2:** Exact `loom.toml` / `loom.lock` schema and multi-artifact
  project ergonomics (single workspace manifest vs. standalone recipe files).
- **Before Stage 2:** Default cache budget policy (explicit opt-in cap vs.
  sensible default) and when automatic bounded collection runs during normal
  commands.
- **Before Stage 2:** Streaming vs. spooling strategy for `ZIP` archives
  (which require seeking to the central directory) without blowing disk or RAM.
- **For Future Extensions:** How the same adapter interface extends to R2 chunk
  remotes and OCI image/layer manifests in Phase 2/3.

