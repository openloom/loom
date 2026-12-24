# PER 0002: Vertical Slice 2 — Declarative Recipes, Archive Adapters, & Three-Tier Retention GC

## Scope & Authoritative Contracts

Implements **RFC 0004 (`0004-declarative-recipes-and-retention.md`)** on top of
PER 0001's verified local core, completing Loom's end-to-end MAP experience so
the entire Turn 0 terminal demo works out of the box:

- **Declarative recipes & lockfiles (`src/recipe.rs`):**
  - Single project-level `loom.toml` (`schema = 1`, `[artifacts.<name>]`,
    optional `platforms` defaulting to `["linux", "macos", "windows"]`,
    `source = { url = "https://...", sha256 = ... }` or
    `source = { path = "relative/path" }`, strict-phase `transforms`:
    `decompress* (gunzip | unzstd) -> unpack (raw | untar | unzip) ->
    tree* (strip_prefix | subpath)`, unknown-key rejection).
  - Canonical `recipe_digest = blake3:<64-hex>` independent of whitespace and
    comments; excludes local `profile_id`/chunk maps.
  - Deterministic atomic `loom.lock` sorted by artifact `name`, recording
    `[artifact.source]` (`kind = "https"` or `"path"`, `size`, `blake3`,
    `sha256`), `[artifact.pipeline]` (`adapter_version = 1`, versioned steps),
    `[artifact.output]` (`wire_version = 1`, `tree_digest`), and
    `[artifact.portability]` (`windows_invalid_names`, `case_collisions`,
    `unicode_normalization_collisions`, `has_symlinks`).
  - Bundler/Cargo-style fast-fail `platforms` check during `loom lock` while
    still storing Linux-only trees (`platforms = ["linux"]`) cleanly on any OS.
  - `~/.loom/config.toml` support for `cache.budget` (default `20 GiB`) and
    `cache.auto_gc` (default `true`), plus human byte-size parsing (`20GiB`,
    `500MiB`, `1024`, etc.).
- **Decoupled acquisition & format interpretation (`src/acquire.rs`):**
  - Stage A (`LocalFileSource` and synchronous `HttpsSource` via `ureq` with
    HTTPS enforcement, HTTPS->HTTP downgrade rejection, cross-origin
    `Authorization` stripping on redirects, connect/read timeouts, and
    dual `BLAKE3` + `SHA-256` `HashingReader` + `max_compressed_bytes`).
  - Stage B (`raw`, streaming `tar` over `MultiGzDecoder`/`zstd`/identity with
    exact outer `HashingReader` EOF draining, and spooled `zip` honoring
    `LOOM_TMPDIR` with Central Directory validation, `Stored`/`Deflate` only,
    no encryption, and `max_path_bytes`-bounded `S_IFLNK` reads).
  - Stage C trust-boundary gate & canonical ingest sink: root `.`/`./` as
    virtual root, multi-segment `strip_prefix` ancestor dir allowance, safe
    skipping of `EntryType::XGlobalHeader`, PAX `GNU.sparse.*` rejection,
    backward-referencing TAR `EntryType::Link` resolution *after*
    `strip_prefix` and *before* `subpath` (accounting logical bomb bytes),
    frozen `mode & 0o100 != 0` executable bit, exact duplicate/conflict
    rejection, symlink-chain containment, and decompression/expansion bomb
    ceilings (`max_compressed_bytes`, `max_uncompressed_bytes`,
    `max_expansion_ratio` with 16 MiB floor, `max_entries`).
- **Unified CLI, three-tier retention, disk transparency, & auto-GC (`src/retention.rs`, `src/ops.rs`, `src/catalog.rs`, `src/main.rs`):**
  - `loom lock [--manifest <path>] [--artifact <name>] [--update]`
  - `loom fetch [--manifest <path>] [--artifact <name>] [--frozen]`
  - Unified `loom checkout [--manifest <path>] [--offline] [--frozen] [--verify] <ref>[:<subpath>] <target>`
    with `lock:<name>`, fail-closed pin-vs-`loom.lock` ambiguity detection,
    auto-fetch on cache miss (safe `LOCK_SH -> release -> LOCK_EX -> re-check ->
    fetch -> release -> LOCK_SH -> re-verify` transition), and durable
    `lockfile_roots` upsert (only on insert/change, skipped cleanly on
    `?immutable=1` read-only stores).
  - `loom status` / `loom cache` surfacing **logical/referenced bytes** and
    **unique/reclaimable bytes** for every Tier 1 pin, Tier 2 live `loom.lock`
    workspace, and Tier 3 cached snapshot.
  - Full three-tier `loom gc [--dry-run] [--cache-budget <size>] [--prune-cache]`
    with live `loom.lock` disk verification (pruning missing/superseded rows,
    retaining on transient I/O errors), GDSF cost/frequency eviction over
    **fractional attributed bytes** (Band A `remote_recipe` strictly before
    Band B unnamed local snapshots), shared-chunk preservation, and
    opportunistic bounded auto-GC (`1.10x` high-water / `0.90x` low-water)
    reusing the mutator's already-held `LOCK_EX`.

## Consequential Expectations (Hypotheses to Verify)

- **E1 (Recipe Schema, `recipe_digest`, & `platforms` Compatibility):**
  Validates strict `loom.toml` grammar (rejects unknown keys, `http://`,
  absolute/`..` local paths, `gunzip -> gunzip`, `gunzip -> unzip`,
  `raw -> strip_prefix`), detects `loom.toml` drift via `recipe_digest`,
  rejects `windows`-invalid / case-colliding archives when `platforms` includes
  `windows`/`macos`, and succeeds when `platforms = ["linux"]` while recording
  exact `[artifact.portability]` facts in `loom.lock`.
- **E2 (Archive Decoders & Trust Boundaries):**
  `raw`, `tar` (`gz`, `zstd`, uncompressed), and `zip` (including `LOOM_TMPDIR`
  spooling) produce bit-identical `TreeDigest`s for identical file trees;
  multi-segment `strip_prefix = "a/b"` allows ancestor `a/` and root `.`/`./`;
  `XGlobalHeader` is skipped safely; backward TAR `EntryType::Link` resolves
  after `strip_prefix` and before `subpath` into independent `File` entries
  sharing chunks; PAX `GNU.sparse.*`, forward hardlinks, `..` traversal,
  symlink-chain escapes, duplicate entries, trailing garbage after gzip EOF,
  and decompression/entry bombs fail closed without committing partial state.
- **E3 (Deterministic Wipe-and-Rebuild + Real HTTP Acquisition):**
  Wiping `~/.loom/store` and running `loom fetch` or `loom checkout` against
  `loom.lock` (both `kind = "path"` and local HTTP test fixture / `ureq` path
  with tampered-byte rejection) reproduces the exact locked `tree_digest` and
  fails closed on byte tampering or `--offline` / `--frozen` violations.
- **E4 (Unified `checkout` Resolution & Fail-Closed Disambiguation):**
  Bare `<name>` resolves pins or `loom.lock` artifacts seamlessly, auto-fetches
  on miss, fails closed with `AmbiguousRef` when a Tier 1 pin and `loom.lock`
  artifact share `<name>` with different `tree_digest`s, and succeeds with
  `pin:<name>`, `lock:<name>`, or `--manifest <path>`.
- **E5 (Three-Tier Durability, Lockfile Liveness, & GDSF Eviction):**
  Deleting or upgrading a project's `loom.lock` automatically drops superseded
  snapshots from Tier 2 into Tier 3 on `loom gc`; Tier 1 pins and Tier 2 live
  `loom.lock` roots never auto-evict; Tier 3 evicts Band A (`remote_recipe`)
  strictly before Band B (unnamed local snapshots); mutually-shared large Tier 3
  snapshots evict properly via fractional attributed bytes; chunks shared with
  any Tier 1/Tier 2 root are never deleted; opportunistic auto-GC reuses held
  `LOCK_EX` cleanly at `1.10x -> 0.90x` budget.
- **E6 (Disk-Cost Transparency in `loom status` / `loom cache`):**
  For two locked toolchain versions sharing chunks plus a Tier 1 pin,
  `loom status` / `loom cache` reports exact logical/referenced bytes and exact
  unique/reclaimable bytes (where unpinning/removing one root frees the exact
  reported unique bytes).

## Review Plan

After `cargo clippy --all-targets -- -D warnings` and `cargo nextest run` pass,
an independent colleague reviewer will audit all new/modified modules against
RFC 0004 and E1–E6 before committing and closing PER 0002.
