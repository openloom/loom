# Canon

Present-tense **Reference and Subsystem Architecture** for Loom.
Everyday descriptive truth lives here; historical design rationale lives in
[`docs/rfcs/`](../rfcs/README.md), and tactical execution/benchmark records live
in `docs/per/`.

## Subsystem Reference

- **[Wire Format and Merkle Identity](wire-format.md)** — Canonical `LOOM` v1
  binary framing (`Tree`, `ChunkMap`), typed BLAKE3 digests, `snap_<ULID>`
  identifiers, prefix-aware `<ref>[:<subpath>]` grammar, `profile_id = 1`
  FastCDC v2020 bounds, and in-tree symlink containment (distilled from
  [RFC 0001](../rfcs/0001-wire-format-and-merkle-identity.md)).
- **[Local Chunk Store, Catalog, and Safe Materialization](local-store-and-materialization.md)** —
  `~/.loom/store/v1/` layout, `BlobStore` / `LooseBlobStore` (`SmallBlobsStore`
  adapter), bundled SQLite catalog schema, `snapshots/<id>.meta` disaster
  recovery, `loom catalog rebuild`, `ingest`, `checkout`, `verify`, and Stage 2
  empirical Gate 1 & Gate 2 outcomes (distilled from
  [RFC 0002](../rfcs/0002-local-store-and-materialization.md)).
- **[In-Place Directory Sync and Crash Recovery](sync-and-recovery.md)** —
  `loom sync` preconditions, tentative three-class host metadata boundary,
  quiescence detection, 4-step commit-before-touch, sibling staging, atomic
  swap / `RENAME_EXCL` fallback, `.loom-journal` state machine, and
  `loom recover` (distilled from
  [RFC 0003](../rfcs/0003-sync-and-crash-recovery.md)).
- **[Declarative Recipes, Archive Adapters, and Retention GC](recipes-and-retention.md)** —
  `loom.toml` / `loom.lock` (including Bundler/Cargo-style `platforms` checks),
  decoupled HTTPS/local/raw/TAR/ZIP acquisition & trust boundaries, `loom lock`
  / `loom fetch`, and three-tier GDSF GC + opportunistic auto-GC (distilled from
  [RFC 0004](../rfcs/0004-declarative-recipes-and-retention.md)).
- **[Read-Only Inspection, Tree Browsing, and Workspace Disk Accounting](inspection-and-accounting.md)** —
  Non-creating `StoreOpenState` / `open_store_readonly`, `Observation<T>`,
  `WarningCollector`, upward workspace discovery (stopping at `.git`), versioned
  `--json` (`schema_version = 1`), four-value CLI exit codes, `RetentionAnalysis`
  set-theoretic accounting, incidence matrix, `loom gc` "what-if" previews,
  zero-blob `loom inspect` / `loom ls` / `loom diff` (including live-directory
  verification), and offline `loom config check|schema` (distilled from
  [RFC 0005](../rfcs/0005-read-only-inspection-and-reports.md),
  [RFC 0006](../rfcs/0006-workspace-disk-accounting-and-cleanup-previews.md),
  and [RFC 0007](../rfcs/0007-browsing-and-comparing-artifact-trees.md)).

## Product Constitution

Durable architectural axioms governing all subsystems live in
[`docs/axioms.toml`](../axioms.toml).

