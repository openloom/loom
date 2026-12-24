---
stage: idea
axioms:
  - inspection-preserves-state
  - portability-and-reality-first
  - shared-legible-truth
---

# RFC: Filesystem Readiness and Store Compatibility

## Summary

Give developers and agents a clear account of what a particular machine and
volume can do before relying on a checkout, running `loom sync`, or upgrading
the `loom` binary — via passive `loom doctor`, explicit destination probes
(`loom doctor --probe <dir>`), `loom sync --check <dir>`, and structured
binary/format compatibility diagnostics.

## Motivation

Cross-platform filesystem behavior varies by *store-to-destination pair*, not
just by OS: APFS clones within a volume, Linux XFS/btrfs clone while ext4
copies, Windows ReFS Dev Drive clones while NTFS copies, and `loom sync`
changes file identities and modification times in ways that can trigger full
rebuilds in some build systems or drop security/desktop metadata in toolchains.

Separately, local-first tools accumulate real state across weeks and binary
installs. When an upgraded store format outpaces an older binary on `PATH` (or
multiple binaries exist across machines), users need to see immediately which
executable ran, which format versions differ (wire, catalog, `.meta`, journal,
recipe), and what is safe to do next — without pretending `loom catalog
rebuild` restores Tier 3 usage or lockfile roots.

## Rough Direction

- **Passive `loom doctor [--json]`:** Strictly read-only report of executable
  path & version, store path, supported vs. actual format versions, pending
  sync journals, lock health, available disk headroom vs. `cache_budget`, and
  explicit `not tested` status for write-dependent capabilities.
- **Explicit write probe (`loom doctor --probe <target-parent>`):** Opt-in
  probe using owned disposable files to test actual store-to-destination CoW
  cloning (`clonefile` / `FICLONE` / ReFS), atomic directory exchange
  (`renameatx_np` / `renameat2`), and case/Unicode normalization sensitivity.
- **`loom sync --check <dir>`:** Preview what `loom sync` would change (mtime
  and inode invalidation, hardlinks, permissions widening under `umask`,
  security/desktop xattrs or Windows ADS) in plain consequences before touching
  anything — reminding users that a preview does not guarantee future
  quiescence.
- **Upgrade & format compatibility rules:** Detect incompatibilities before any
  write, report exact binary and format versions, and define rehearsal and
  rollback requirements before introducing the first schema v2 change.

## Explicit Boundary

- No hidden exploratory writes during passive `doctor` or `status`.
- No built-in self-updater or speculative migration framework before an actual
  incompatible format change exists.
- No blanket claim that every filesystem behaves like APFS.

## Unresolved Questions

- Should `loom sync --check` reuse the exact metadata walker as `loom sync`
  (returning a typed preflight report without chunking) so the check and the
  real operation can never drift?
- What Windows 11 Dev Drive (ReFS) facts should `loom doctor` surface (e.g.
  volume filesystem name, Developer Mode symlink capability)?
- When the first incompatible catalog change eventually arrives, should
  upgrade mechanics split into a dedicated RFC?

