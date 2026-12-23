# Astra 6.3 Colleague Review — Round 1

## Core Thesis
Loom should promise that artifacts can be reconstructed, shared, and used as ordinary files—not that arbitrary deduplicated bytes can be exposed as ordinary files for free. Ship a **chunk-addressed artifact store with selective whole-file acceleration**, not two mandatory stores. Separate logical representation (machine/strategy-independent) from physical representation (local implementation choices).

## Key Findings & Corrections
1. **Decouple Tree Identity from Chunking Profile:**
   - Trees should reference whole-file content digests (`file_digest = blake3(bytes)`), with separately addressable chunk maps (`ChunkMap` / `FileRecipe`) for reconstructing those files.
   - Rechunking with a future file-type-specific strategy never changes artifact identity.
2. **OS Semantics Clarifications:**
   - APFS `clonefile(2)` permits directories but clones items individually and Apple strongly discourages directory cloning in favor of `copyfile(3)`; cannot assemble separate chunk files.
   - Linux `FICLONERANGE` and Windows ReFS block cloning require matching block/cluster alignment modulo block size; advancing both offsets by an unaligned prefix does NOT align mismatched offsets, and rounding CDC cuts destroys insertion resynchronization.
   - `copy_on_write` 0.2.3 wraps `reflink-copy` on Unix and exposes `reflink_file_sync`; `reflink-copy` 0.1.34 already implements Windows ReFS + range APIs directly.
3. **Do Not Expose Authoritative Store Files via Hardlinks by Default:**
   - Even with `mode & !0o222`, a same-user store file can be `chmod +w`'d and shares inode/xattrs/ACLs.
   - Default to CoW or independent copies -> every checkout is independent, eliminating `detach`.
4. **Two Distinct Durability Models:**
   - Reconstructible cache (pinned remote recipes + lock records) is evictable under budget/LRU.
   - Local-only snapshots (`ingest` / `sync`) are durable user state and must never be silently evicted by a quota.
   - Recipes require source digest, explicit unpacking/transform steps, adapter/schema version, and resulting tree digest; lockfiles live outside the evictable cache.
5. **Consistency, Trust Boundaries, and Atomicity:**
   - No race-free snapshot of arbitrary live directories; require quiescence, avoid `mmap` `SIGBUS` via bounded streaming, fail closed on traversal errors.
   - Archive/projection trust boundaries: path traversal, absolute paths, Windows reserved/drive names, case/normalization collisions, symlink escapes, archive duplicates, expansion limits, unsupported file kinds.
   - FS + DB are not one ACID transaction: publish verified immutable objects before committing DB references; coordinate GC with exclusive store mutation lock in MAP.
6. **Pressure-Test of Mandatory Two-Layer Proposal:**
   - Mandatory Layer 2 causes 2x–3x disk amplification for unique hot files (up to 30 GiB for a 10 GiB file; 40 GiB peak during `sync`).
   - Fifty 2 GiB versions with 90% chunk overlap still occupy 100 GiB if checked out simultaneously as independent CoW files.
   - Evicting a hot file does not reclaim blocks still held by APFS/Btrfs clones (LRU tracks cache names, not physical savings).
   - Operational rule: only materialize an accelerator when it avoids enough future work to justify its cost; never require it to complete a checkout. Single-chunk whole files can be cloned directly; on multi-chunk cold miss, assemble directly into the staged destination and optionally CoW-clone back into the accelerator before publishing.
7. **Honest OCI / Synthesizer Framing:**
   - An OCI layer is a tar changeset (with whiteouts and metadata), not a flattened directory, and OCI digests hash the exact compressed blob and uncompressed `DiffID` tar byte stream. Re-synthesizing a tar does not preserve original digests unless original tar structure/bytes are retained or a new image is published.
8. **MAP Framing & Vertical Slice:**
   - "Describe an artifact once, materialize exactly the files you need anywhere, and reuse the bytes across versions and projects."
   - Riskiest vertical slice first: multi-chunk local ingest -> verified restore -> interrupted sync -> recovery -> GC, then remote HTTPS/TAR/ZIP adapters over the same representation.
   - Keep `redb` v5 vs bundled SQLite (`rusqlite`) open for decision; prefer bundled SQLite for nontrivial reachability/retention/diagnostics.
