# PER 0001: Vertical Slice 1 — Wire v1, Local Store, Catalog Rebuild, & Crash-Safe Sync

## Scope & Authoritative Contracts

Implements the riskiest vertical slice of Loom's accepted MAP RFCs so an
interrupted `loom sync`, concurrent `loom gc`, or wiped `catalog.sqlite` can
never cost a user their only copy of an artifact:

- **RFC 0001 (`0001-wire-format-and-merkle-identity.md`):** `LOOM` v1 `Tree`
  and `ChunkMap` canonical binary codec, typed BLAKE3 digests (`FileDigest`,
  `ChunkDigest`, `TreeDigest`, `MapDigest`), canonical `blake3:<64-hex>` &
  `snap_<26-UPPERCASE-ULID>` formatting, unified identifier validation,
  prefix-aware `<ref>[:<subpath>]` parser, frozen `mode & 0o100 != 0`
  executable bit, Tier A/B portability checks, and in-tree symlink-chain
  containment (hop limit + cycle detection).
- **RFC 0002 (`0002-local-store-and-materialization.md`):** `~/.loom/store/v1/`
  layout, `BlobStore` trait + `LooseBlobStore` (atomic temp+fsync+rename,
  read-only `0444`, Windows read-only clear on delete, verifying `open_read`,
  `try_clone_into` via `reflink-copy`), FastCDC v2020 `profile_id = 1`
  (`128/512/2048 KiB`, norm=1, seed=0, bypassing `StreamCDC`'s 2 MiB buffer for
  `<= 128 KiB`, zero `unsafe mmap`), bundled SQLite catalog (`WAL`,
  `synchronous=FULL`, `foreign_keys=ON`, macOS `PRAGMA fullfsync = ON`,
  `?immutable=1` read-only support), `fs4` store locking (`LOCK_SH`/`LOCK_EX`
  with safe release-reacquire transitions), checksummed `snapshots/<id>.meta`
  exports + multi-pin rewrites + `loom catalog rebuild` (including replaying
  live `.loom-journal` files), `loom ingest`, `loom checkout`, `loom pin`,
  `loom unpin`, `loom verify`, and local `loom gc [--dry-run]`.
- **RFC 0003 (`0003-sync-and-crash-recovery.md`):** `loom sync` fail-closed
  pre-flight checks (including CWD-outside-`<dir>` and tentative three-class
  host metadata boundary with `--allow-lossy-metadata`), three-stage quiescence
  detection, strict 4-step commit-before-touch (`chunks -> .meta ->
  .loom-journal -> SQLite`), pre-flight free-space guardrail (`+5%`), sibling
  staging + full digest verification + barrier `F_FULLFSYNC`, atomic exchange
  (`renameatx_np(RENAME_SWAP)` / `renameat2(RENAME_EXCHANGE)`) + Path B
  two-rename fallback (rewriting `backup_name`), identity-based recovery state
  machine (States 1, 2, 3a, 3b, 4), `loom recover [--dry-run | --ack-manual]`,
  `LOCK_SH`-first startup recovery check, and honest telemetry.

**Explicitly deferred to PER 0002 / PER 0003:**
- RFC 0004 declarative recipes (`loom.toml`/`loom.lock`, `loom lock`/`loom fetch`,
  HTTPS/TAR/ZIP adapters, Tier 2 `lockfile_roots` verification, and Tier 3
  budgeted GDSF auto-GC) — though the unified SQLite schema tables
  (`lockfile_roots`, `usage`) are created now so PER 0002 slots in with zero
  schema migration churn.
- Stage 2 Gate 1 empirical FastCDC benchmark suite and Windows 11 Dev Drive
  ReFS empirical probe (required before promoting RFC 0001/0002 to Stage 3
  `available`).

## Consequential Expectations (Hypotheses to Verify)

- **E1 (Wire & Chunker Determinism):** All 3 RFC 0001 golden byte/digest
  vectors (`BLAKE3("")`, empty `Tree` `5ed249c6...`, 54-byte empty `ChunkMap`
  `6da0e27b...`) match bit-for-bit; round-trip encode/decode is bijective and
  rejects unsorted entries, duplicates, invalid tags, overflowed chunk sums,
  and trailing bytes; single-chunk fast path (`<= 128 KiB`) and `StreamCDC`
  (`> 128 KiB`) agree on digests and reconstruct multi-chunk files bit-for-bit;
  in-tree symlink-chain validation blocks `a/b/up -> ../..` +
  `a/b/escape -> up/../../etc/passwd` and cycles.
- **E2 (APFS CoW & Isolation):** On macOS APFS, `LooseBlobStore::try_clone_into`
  returns `CloneOutcome::Cloned` for single-chunk files, mutating checked-out
  files never alters store blobs or sibling checkouts, `open_read` / `loom
  verify` / `loom checkout --verify` catch a corrupted chunk blob, and subtree
  checkout (`<ref>:/bin`) never reads untouched sibling `Tree` objects.
- **E3 (`loom sync` Preconditions, Quiescence, & Metadata):** On macOS APFS,
  `loom sync` executes Path A (`renameatx_np(RENAME_SWAP)`), rejects `loom sync`
  from inside `<dir>`, rejects Class 2/3 xattrs (`com.apple.quarantine`,
  `user.test`, `com.apple.FinderInfo`) and owner-restricted `0o600` by default
  while ignoring Class 1 (`com.apple.provenance`), accepts
  `--allow-lossy-metadata` with logged drops, and aborts cleanly before swap if
  a file mutates during staging.
- **E4 (Crash-Point Recovery Across All Boundaries):** Deterministic crash
  injection hooks across every durability/swap boundary (`after_chunks`,
  `after_meta`, `after_journal_preparing`, `after_db_commit`, `mid_staging`,
  `after_staged`, `after_orig_to_backup` on Path B, `after_swap_before_finalize`,
  `after_finalize_before_backup_delete`, `mid_backup_delete`) plus post-swap
  user edits in `<dir>` and State 4 external interference prove:
  - zero data loss,
  - zero leaked `'reserved'` pins without a tracking journal,
  - States 1, 2, 3a, 3b recover cleanly and emit a `stderr` notice,
  - post-swap edits in `<dir>` after `phase = "staged"` do NOT falsely trigger
    State 4,
  - State 4 preserves all directories, keeps `reserved_tag` locked against
    competing `loom sync --name`, and releases cleanly on
    `loom recover --ack-manual <op-uuid>` (unlinking temporary `.meta`).
- **E5 (Empty-DB Catalog Rebuild):** Deleting `catalog.sqlite` (including with
  multiple pins on one snapshot after a partial `loom unpin`, AND while a State
  4 `.loom-journal` with a `reserved` pin is active) and running `loom catalog
  rebuild` restores `objects`, `tree_edges`, `map_chunks`, `chunk_map_index`,
  `snapshots`, `snapshot_maps`, active pins (without resurrecting unpinned tags),
  and the State 4 `'reserved'` pin lock, and `loom checkout` reproduces every
  file bit-for-bit.
- **E6 (GC Integrity & Concurrency):** `loom gc [--dry-run]` preserves all
  chunks reachable from Tier 1 pins (`active` and `reserved`) and active
  `.loom-journal` snapshots, sweeps unreachable `objects`, `tree_edges`,
  `map_chunks`, **`chunk_map_index`**, and blobs cleanly, cleans stale
  interrupted-`unpin` `.meta` leftovers whose `snapshot_id` exists in SQLite
  with zero pins/journals, and fails closed if an unindexed `.meta` file has no
  `snapshots` row in SQLite.

## Module Architecture

```text
src/
  lib.rs          # Public library exports
  main.rs         # CLI entrypoint (clap v4 + anstyle + miette)
  error.rs        # miette + thiserror user-facing diagnostics
  wire.rs         # RFC 0001 digests, Tree/ChunkMap codec, ref parser, identifiers, Tier A/B & symlink-chain validation
  chunker.rs      # RFC 0002 FastCDC v2020 profile_id=1 bounded streaming chunker (no mmap)
  blob.rs         # RFC 0002 BlobStore trait + LooseBlobStore + reflink-copy
  meta.rs         # RFC 0002 checksummed snapshots/<id>.meta binary export & reader
  catalog.rs      # RFC 0002 bundled SQLite catalog, fs4 store lock, catalog rebuild
  ops.rs          # RFC 0002 ingest, checkout, pin/unpin, verify, gc
  fs_meta.rs      # RFC 0003 platform file/dir identities, fsync/F_FULLFSYNC, statvfs, three-class metadata checks, atomic swap
  journal.rs      # RFC 0003 checksummed journal/<op-uuid>.loom-journal codec
  sync.rs         # RFC 0003 loom sync + crash-point hooks + identity-based recovery state machine
```

## Review Plan

After all unit, integration, crash-injection, and real CLI APFS smoke tests pass
with zero `clippy` warnings, a fresh independent colleague reviewer will inspect
this PER plan, RFCs 0001–0003, the implementation, and test output to verify
each expectation and probe for missed edge cases before committing and reporting
readiness.
