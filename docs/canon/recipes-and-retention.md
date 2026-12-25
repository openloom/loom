# Declarative Recipes, Archive Adapters, and Three-Tier Retention GC

*Authoritative present-tense reference for `loom.toml`, `loom.lock`,
acquisition/archive decoders, `loom status` / `loom cache`, and three-tier GC
(originating in [RFC 0004](../rfcs/0004-declarative-recipes-and-retention.md),
implemented in `src/recipe.rs`, `src/acquire.rs`, and `src/retention.rs`).*

## `loom.toml` and `loom.lock`

- **Project manifest (`loom.toml`, `schema = 1`):** Closed TOML 1.0 schema
  (`deny_unknown_fields`) declaring `[artifacts.<name>]` entries with:
  - `platforms` (optional subset of `["linux", "macos", "windows"]`, default
    all three),
  - `source`: `{ url = "https://..." }` with optional `sha256 = "sha256:..."`
    (HTTPS-only) or `{ path = "project/relative/file" }` (no leading `/` or
    `..` escapes),
  - `transforms`: strict ordered phases (`gunzip | unzstd` at most once ->
    exactly one of `raw` | `untar` | `unzip`, with `unzip` forbidding an outer
    decompressor -> `strip_prefix*` then `subpath*`, forbidden after `raw`).
- **Canonical `recipe_digest`:** BLAKE3 hash of sorted platforms, source, and
  normalized transforms; excludes local `profile_id` and chunk layout.
- **Lockfile (`loom.lock`, `schema = 1`):** Atomically written alongside
  `loom.toml`, sorted by artifact `name`. Pins `[artifact.source]` (`kind`,
  `size`, `blake3`, `sha256`), `[artifact.pipeline]` (`adapter_version = 1`,
  per-step `version = 1`), `[artifact.output]` (`wire_version = 1`,
  `tree_digest`), and `[artifact.portability]`. `loom lock` fails fast if
  computed portability facts violate any declared platform in `platforms`,
  while allowing Linux-only trees (`platforms = ["linux"]`) to lock and cache
  on any OS.

## Decoupled Acquisition and Archive Trust Boundaries

- **Stage A (Acquisition):** `LocalFileSource` (symlink-contained to project
  root, `O_NOFOLLOW`, regular files only) and synchronous `ureq` `HttpsSource`
  (RFC 3986 redirect resolution, case-insensitive HTTPS->HTTP downgrade
  rejection, cross-origin `Authorization` stripping, connect/read timeouts,
  dual streaming BLAKE3 + SHA-256 `HashingReader`, `max_compressed_bytes =
  4 GiB`).
- **Stage B & C (Decoders & Trust Gate):**
  - `raw` / `tar` (`MultiGzDecoder` / `zstd` / uncompressed): Outer decompressed
    streams wrap `SharedBombCounter` (enforcing `max_uncompressed_bytes = 16 GiB`
    and `max_expansion_ratio = 100x` with a `16 MiB` floor across payloads, PAX
    headers, and trailing zero padding), followed by exact outer `HashingReader`
    EOF verification rejecting unexpected trailing bytes.
  - `tar` specifics: Root `.`/`./` treated as virtual root; multi-segment
    `strip_prefix` allows ancestor directories; `EntryType::XGlobalHeader` /
    `XHeader` safely skipped while counted against `max_entries = 500_000`;
    PAX `GNU.sparse.*` keys are rejected; `entry.size()` honors PAX
    sizes; backward `EntryType::Link` hardlinks resolve after `strip_prefix`
    and before `subpath` into independent `File` entries sharing chunks (with
    logical bomb accounting; forward, self, and non-file hardlinks are rejected).
  - `zip` specifics: Local ZIPs verify stat stability before/after decoding;
    HTTPS ZIPs spool into `LOOM_TMPDIR` or `~/.loom/store/v1/tmp/` (auto-unlinked
    on drop); `archive.validate_header_consistency()` verifies Central
    Directory vs. Local File Header consistency; raw names enforce strict UTF-8;
    only `Stored` and `Deflated` unencrypted entries are allowed; `S_IFLNK`
    reads cap at `max_path_bytes`.

## Three-Tier Durability, Retention GC, and Disk Transparency

| Tier | Members | Auto-Evictable? |
| --- | --- | --- |
| **Tier 1** | Explicit pins (`loom pin`, `--name`), `'reserved'` sync pins, active `.loom-journal` roots | **Never** (backed by `snapshots/<id>.meta`) |
| **Tier 2** | Snapshots referenced by verified-live `loom.lock` files on disk (`lockfile_roots`) | **Never while referenced** (re-verified on disk during GC; transient I/O errors retain conservatively) |
| **Tier 3** | Unreferenced `remote_recipe` snapshots (**Band A**) and unnamed local snapshots (**Band B**) | **Yes** under budget (default `20 GiB` in `~/.loom/config.toml`; Band A strictly before Band B) |

- **Eviction scoring:** 7-day exponentially time-decayed GDSF over **fractional
  attributed bytes** $\sum_{c \in C(e) \cap U} \text{len}(c) / \text{refcount}_U(c)$
  (preventing mutually-shared Tier 3 snapshots from resisting eviction). Chunks
  shared with any Tier 1 or Tier 2 root are never deleted.
- **Opportunistic auto-GC:** Runs at the end of mutators (`lock`, `fetch`, cold
  `checkout`, `ingest`, and post-journal-deletion `sync`) reusing the held
  `LOCK_EX`. After a fast in-DB logical check, verifies physical
  `evictable_bytes > 1.10 × budget` before sweeping down to `0.90 × budget`,
  counting the newly created snapshot in `U` while excluding it from eviction.
- **`loom lock` / `loom fetch` / `loom checkout` flags:**
  - `loom lock [--manifest] [--artifact] [--update]` writes `loom.lock`
    atomically *before* updating & pruning `lockfile_roots`.
  - `loom fetch [--manifest] [--artifact] [--frozen]` pre-warms the store;
    `--frozen` enforces full-manifest lockfile parity (no missing, drifted, or
    extra stale artifacts).
  - `loom status` / `loom cache` defaults to workspace-scoped accounting when
    inside a project (walking upward to `.git`) and `store_summary` outside one;
    `loom status --all` displays the global inventory and disjoint chunk-set
    incidence matrix (see [Read-Only Inspection and Workspace Disk Accounting](inspection-and-accounting.md)).
