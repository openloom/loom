---
title: CLI Reference
description: Everyday commands, local snapshot and sync commands, and store health and maintenance commands.
---

All commands accept `--store <PATH>` (or `LOOM_STORE`; defaults to
`~/.loom/store/v1`).

## Everyday

| Command | Purpose |
| --- | --- |
| `loom checkout [--manifest <path>] [--offline] [--frozen] [--verify] <ref>[:<subpath>] <target>` | Materialize an artifact or subtree as ordinary independent files. Refuses non-empty targets and ambiguous bare pin-vs-lock names. |
| `loom status` *(alias: `loom cache`)* | Non-creating overview of stored chunks, Tier 1 pins, Tier 2 `loom.lock` workspaces (including `[unreadable]` and `[stale]`), Tier 3 cache, and any unreadable journals. |
| `loom fetch [--manifest <path>] [--artifact <name>] [--frozen]` | Pre-populate the local store from `loom.lock` without writing a working tree. |
| `loom lock [--manifest <path>] [--artifact <name>] [--update]` | Resolve `loom.toml`, verify declared `platforms`, cache artifacts, and write `loom.lock` atomically. |

## Local Snapshots & Sync

| Command | Purpose |
| --- | --- |
| `loom ingest <source> [--name <tag>]` | Copy a local directory into the chunk store. Named snapshots are Tier 1 pins; unnamed snapshots are Tier 3 cache. |
| `loom sync <dir> [--name <tag>] [--allow-lossy-metadata]` | Crash-recoverable in-place replacement of a quiescent local directory with store-backed independent copies. |
| `loom pin <ref> [--name <tag>]` | Protect an existing snapshot, tree, or cached lockfile artifact in Tier 1 (never auto-evicted). |
| `loom unpin <name\|snap_ULID>` | Remove a Tier 1 pin so unshared chunks become eligible for `loom gc`. |

## Store Health & Maintenance

| Command | Purpose |
| --- | --- |
| `loom verify` | Non-creating BLAKE3 verification of every catalog object, index count, chunk blob on disk, and `.meta` export. |
| `loom gc [--dry-run] [--cache-budget <size>] [--prune-cache]` | Prune stale lockfile rows, evict over-budget Tier 3 cache (Band A before Band B), and sweep unreachable objects and chunks. |
| `loom recover [--dry-run \| --ack-manual <op-uuid>]` | Preview or finish interrupted `loom sync` journals using filesystem identity checks. `--dry-run` and `--ack-manual` are mutually exclusive. |
| `loom catalog rebuild` | Reconstruct `catalog.sqlite` from `snapshots/*.meta`, live `journal/*.loom-journal`, and `chunks/`. |
