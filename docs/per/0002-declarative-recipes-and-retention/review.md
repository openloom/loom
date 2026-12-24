# PER 0002 Review & Closure Record

## Evaluator
Independent colleague reviewer (`per-0002-reviewer`) inspecting `plan.md`,
RFC 0004 §§1–7, `src/recipe.rs`, `src/acquire.rs`, `src/retention.rs`,
modifications across `src/ops.rs`, `src/catalog.rs`, `src/sync.rs`,
`src/error.rs`, and `src/main.rs`, and `tests/recipes_and_retention.rs` across
two rounds (including crate-internal audits of `zip 9.10.1`, `zstd 0.14.6`, and
`flate2 1.1.11`).

## Key Review Findings & Resolutions
Round 1 surfaced **11 real Must-Fix bugs** plus **6 Worth-Tightening items**—all
resolved, regression-tested, and re-verified clean in Round 2:

1. **Archive & HTTP security hardening (`src/acquire.rs`):**
   - Wrapped outer `MultiGzDecoder`, `zstd::Decoder`, and `tar` streams (including
     `drain_zero_padding`) in `SharedBombCounter` so post-EOA zero-bombs cannot
     bypass `max_uncompressed_bytes` / `max_expansion_ratio`, and counted
     `XGlobalHeader`/`XHeader` against `max_entries`.
   - Added `archive.validate_header_consistency()` for ZIP Central Directory vs.
     Local File Header verification and strict `std::str::from_utf8(entry.name_raw())`
     (blocking `zip`'s silent CP437 fallback).
   - Fixed TAR PAX `size` handling (`entry.size()`) and fail-closed PAX/mode
     decoding.
   - Replaced naive string redirect joining with RFC 3986 `resolve_redirect_url`
     (handling `//`, rootless/query URLs, and case-insensitive HTTPS->HTTP
     downgrade rejection).
   - Added local ZIP stat-stability checks before/after decoding.
2. **Recipe, lockfile, & `--frozen` parity (`src/recipe.rs`, `src/retention.rs`, `src/ops.rs`):**
   - Rejected `strip_prefix` after `subpath` fail-closed.
   - Wired full-manifest `--frozen` verification across `fetch` and `checkout`.
   - Deferred `lockfile_roots` upserts and added `prune_stale_lockfile_rows`
     strictly *after* `loom.lock` persists atomically.
   - Fixed per-pair combined case + Unicode NFC/NFD collision tracking in
     `compute_tree_portability`, added `LoomLock` duplicate-name and
     `adapter_version`/`step.version`/`wire_version` checks, preserved
     untouched lockfile entries verbatim under `--artifact`, and isolated
     `--store` config loading from `~/.loom/config.toml`.
3. **Three-tier retention, auto-GC hysteresis, & `loom status` (`src/retention.rs`):**
   - Added `high_water_trigger` so opportunistic auto-GC checks exact physical
     `evictable_bytes_before > 1.10x` before sweeping to `0.90x`.
   - Kept `protect_snapshot` inside `U` (counted in `evictable_bytes`) while
     excluding it only from eviction victim selection.
   - Replaced redundant `inflation_l` loop addition with 7-day exponential
     time-decay GDSF over fractional attributed bytes.
   - Accounted active `journal/*.loom-journal` snapshots as Tier 1 `in_flight`
     roots in `loom status` / `loom cache`.

## Verification Evidence
- `cargo clippy --all-targets -- -D warnings`: clean (0 warnings).
- `cargo nextest run`: 21/21 passing (9 unit tests + 12 integration tests across
  `tests/vertical_slice.rs` and `tests/recipes_and_retention.rs`).
- `rfc-flow check`: passed.

## Scope Remaining Before Stage 2 -> Stage 3 (`available`)
- **PER 0003:** Stage 2 empirical benchmark suite (Gate 1 FastCDC bounds across
  `64/256/1024`, `128/512/2048`, `256/1024/4096 KiB` vs. whole-file CAS; Gate 2
  `small_blobs` evaluation), Windows 11 Dev Drive ReFS empirical probe, and
  distilling present-tense contracts into `docs/canon/`.
