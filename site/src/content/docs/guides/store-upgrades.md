---
title: Upgrades and Store Compatibility
description: What happens when a store format is newer than your loom binary, and what catalog rebuild does and does not restore.
---

Local tools outlive single installs. You might have one `loom` binary in
`~/.cargo/bin`, another in a worktree or CI image, and a store in
`~/.loom/store/v1/` that has accumulated weeks of snapshots.

## When a store is newer than your binary

`catalog.sqlite` records its schema version in `PRAGMA user_version` (currently
`2`, with automatic additive `1 → 2` migration on writable open and
zero-mutation v1/v2 read-only compatibility). Every read and write path checks
that version before touching data.

If you run an older `loom` binary against a newer store, Loom stops before
writing, exits with status `2` (compatibility refusal), and prints both the
store's version and the exact binary path and version you invoked:

```text
store catalog schema version 3 is newer than version 2 supported by loom 0.1.0 (`/Users/.../.cargo/bin/loom`)
```

Check `which -a loom` and upgrade the active binary rather than deleting or
rebuilding the catalog.

## What `loom catalog rebuild` restores — and what it does not

Loom writes checksummed rebuild records to `snapshots/<snapshot-id>.meta` for
every durable Tier 1 pin and every in-flight `loom sync` journal (using
selective `LMTA` v1/v2 encoding so pin `--reason` notes round-trip while
snapshots without reasons stay v1-readable). If `catalog.sqlite` is deleted or
corrupted:

```sh
loom catalog rebuild
loom verify
```

Be clear about the exact recovery boundary:

- **Restored completely:** every Tier 1 pinned snapshot (including pin names
  and `--reason` notes), every reserved `loom sync` pin backed by an active
  `.loom-journal`, and all associated `Tree` and `ChunkMap` objects and indexes
  (verified against `chunks/`).
- **Not stored in `.meta`:** Tier 2 `lockfile_roots` workspace rows, Tier 3
  cache usage telemetry, and unpinned Tier 3 snapshots. Run `loom fetch` inside
  active projects to re-register their `loom.lock` workspaces (reusing any
  chunks still on disk in `chunks/`).

## Read-only mounts and uncheckpointed WAL files

Inspecting a store (`loom status`, `loom verify`, `loom gc --dry-run`, `loom
recover --dry-run`, `loom unpin --dry-run`) never creates files or mutates the
catalog. On a writable directory, Loom opens `catalog.sqlite` in consistent
read-only mode (`live_wal`) so recent WAL commits remain visible. On a
read-only mount, Loom falls back to `immutable_no_wal` only when no non-empty
`catalog.sqlite-wal` file is present; if an uncheckpointed WAL exists, Loom
exits with status `2` (`loom::store::readonly_wal`) rather than serving stale
pre-WAL rows.
