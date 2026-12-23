---
stage: idea
axioms:
  - ax:independence-over-aliasing
  - ax:optional-acceleration
  - ax:portability-and-reality-first
---

# RFC: Local Chunk Store, Catalog, and Safe Materialization

## Summary

Define `~/.loom/store/v1/`—a loose FastCDC v2020 chunk store behind a `BlobStore`
trait, a bundled SQLite catalog backed by independent per-snapshot `.meta`
rebuild exports, and safe CoW-or-streaming materialization with no hardlinks.

## Motivation

Multi-chunk FastCDC files cannot be reified onto disk via whole-file reflinks or
hardlinks (APFS lacks public sub-file extent cloning; Linux `FICLONERANGE` and
Windows ReFS require block/cluster alignment that CDC cuts violate). Meanwhile,
hardlinking store files risks cross-project corruption via same-user `chmod`,
and `unsafe mmap` on live user directories risks `SIGBUS`. Loom needs a
physically sound local storage and checkout engine that works safely everywhere
first, then accelerates selectively where OS support and benchmarks justify it.

## Rough Direction

- **`BlobStore` trait & loose chunks:** Verified `put_if_absent` (write temp +
  fsync + atomic rename), bounded streaming `open_read`, `delete`, and optional
  `try_clone_into` (`reflink-copy`, where unsupported CoW is an ordinary
  outcome, not an I/O failure). Never leak raw store paths above `BlobStore`.
- **FastCDC v2020 baseline:** Start with `128 / 512 / 2048 KiB` (normalization 1,
  seed 0, per-file reset, pinned Gear tables & golden boundary vectors),
  bypassing `StreamCDC`'s 2 MiB buffer for files `<= 128 KiB`. No `unsafe mmap`
  on live user files.
- **Bundled SQLite catalog + `.meta` safety net:** `rusqlite` (`bundled`), WAL,
  `synchronous=FULL`, `foreign_keys=ON`, OS `flock` (shared for readers through
  materialization, exclusive for mutators/GC). Store canonical `Tree` and
  `ChunkMap` bytes in `objects(kind, digest, bytes)` with rebuildable edge
  indexes, plus checksummed `snapshots/<id>.meta` exports on disk so an empty
  catalog can be rebuilt without losing durable snapshots.
- **Safe materialization (no hardlinks, no `.loom-receipt`):** Single-chunk
  files attempt CoW reflink via `BlobStore::try_clone_into` and fall back to
  verified copy; multi-chunk files stream-assemble directly into the staged
  destination while verifying chunk + whole-file digests. Fail closed on trust
  boundaries (traversal, symlink escape, reserved names, case collisions) before
  touching target.
- **Benchmark-gated optimizations:** Keep tiny chunks (`< 4 KiB`) loose
  initially and evaluate a SQLite `small_blobs` backend and optional bounded
  CoW whole-file accelerator only against explicit benchmark gates.

## Unresolved Questions

- **Before Stage 2:** Exact FastCDC profile winner (`64/256/1024`,
  `128/512/2048`, or `256/1024/4096` KiB) measured on real toolchains,
  dependency upgrades, incremental builds, and shifted large binaries.
- **Before Stage 2:** Windows ReFS empirical validation of `reflink-copy`
  (cluster alignment, Dev Drive behavior, error codes).
- **During Stage 2:** Exact schema of `snapshots/<id>.meta` and automated
  empty-DB rebuild test harness.
- **In Stage 3:** Whether repeat multi-chunk checkout workloads actually justify
  building the optional bounded whole-file CoW accelerator.

