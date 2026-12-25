---
title: CLI Reference
description: Everyday commands, local snapshot and sync commands, store health and maintenance commands, versioned JSON output, and exit codes.
---

All commands accept `--store <PATH>` (or `LOOM_STORE`; defaults to
`~/.loom/store/v1`).

Commands that inspect or manage store state (`status`/`cache`, `verify`, `gc`,
`recover`, and `unpin` — both with and without `--dry-run`) also accept
`--json` to emit a single `schema_version = 1` JSON document on `stdout` with
empty `stderr`.

Commands that resolve a project manifest (`status`, `lock`, `fetch`,
`checkout`, and `pin`) walk upward from the current directory to the nearest
enclosing `loom.toml` or `loom.lock`, stopping at a `.git` boundary, unless
`--manifest <path>` is passed explicitly.

## Everyday

| Command | Purpose |
| --- | --- |
| `loom checkout [--manifest <path>] [--offline] [--frozen] [--verify] <ref>[:<subpath>] <target>` | Materialize an artifact or subtree as ordinary independent files. Refuses non-empty targets and ambiguous bare pin-vs-lock names. |
| `loom status [--all] [--manifest <path>] [--reconcile-disk] [--max-columns <N>] [--no-truncate]` *(alias: `loom cache`)* | Strictly non-creating inspection. Defaults to the enclosing workspace (7-state drift + 5-quantity chunk partition) or concise store summary outside a project; `--all` shows all Tier 1 pins, Tier 2 workspaces, Tier 3 cache, attention items, and the disjoint shared chunk-set incidence matrix. |
| `loom fetch [--manifest <path>] [--artifact <name>] [--frozen]` | Pre-populate the local store from `loom.lock` without writing a working tree. |
| `loom lock [--manifest <path>] [--artifact <name>] [--update]` | Resolve `loom.toml`, verify declared `platforms`, cache artifacts, and write `loom.lock` atomically. |

## Local Snapshots & Sync

| Command | Purpose |
| --- | --- |
| `loom ingest <source> [--name <tag>] [--reason <text>]` | Copy a local directory into the chunk store. Named snapshots are Tier 1 pins (optionally carrying `--reason`); unnamed snapshots are Tier 3 cache. |
| `loom sync <dir> [--name <tag>] [--reason <text>] [--allow-lossy-metadata]` | Crash-recoverable in-place replacement of a quiescent local directory with store-backed independent copies. `--reason` requires `--name`. |
| `loom pin <ref> [--name <tag>] [--reason <text>]` | Protect an existing snapshot, tree, or cached lockfile artifact in Tier 1 (never auto-evicted), optionally recording a human reason. |
| `loom unpin <name\|snap_ULID> [--dry-run]` | Remove a Tier 1 pin so unshared chunks become eligible for `loom gc`. `--dry-run` previews pin metadata, sibling pins, and exact chunk impact without modifying the store. |

## Store Health & Maintenance

| Command | Purpose |
| --- | --- |
| `loom verify` | Non-creating BLAKE3 verification of every catalog object, `tree_edges` / `map_chunks` index count, chunk blob on disk, and `.meta` export. |
| `loom gc [--dry-run] [--cache-budget <size>] [--prune-cache] [--what-if-drop <root>...] [-i\|--interactive]` | Prune stale lockfile rows, evict over-budget Tier 3 cache (Band A before Band B), and sweep unreachable objects and chunks. Use `--dry-run --what-if-drop <root>...` to evaluate multi-root union drops (human or `--json`), or `-i` / `--interactive` for a read-only terminal selector that prints copyable commands. |
| `loom recover [--dry-run \| --ack-manual <op-uuid>]` | Preview or finish interrupted `loom sync` journals using filesystem identity checks. `--dry-run` and `--ack-manual` are mutually exclusive. |
| `loom catalog rebuild` | Reconstruct `catalog.sqlite` from `snapshots/*.meta`, live `journal/*.loom-journal`, and `chunks/`. |

## Exit Codes

Loom uses a four-value exit-code table identically in human and `--json` modes:

| Exit Code | Meaning |
| --- | --- |
| **`0`** | Success (including `loom status` and `loom gc --dry-run` on an absent store). |
| **`1`** | General, I/O, or incomplete store error (such as missing/uninitialized `catalog.sqlite`, or `loom verify` on an absent store). |
| **`2`** | Policy, integrity, or compatibility refusal (`--frozen` drift, `--offline` miss, digest/index mismatch, newer store schema, read-only uncheckpointed WAL, `--interactive` without a TTY, or `--json` on an unsupported command). |
| **`3`** | Ambiguous sync recovery (State 4 journal requiring manual inspection and `loom recover --ack-manual`). |
