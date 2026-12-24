---
stage: idea
axioms:
  - inspection-preserves-state
  - shared-legible-truth
---

# RFC: Read-Only Artifact and Store Inspection

## Summary

Define a shared, non-creating Rust inspection API and versioned `--json` output
contract across Loom's read commands (`status`, `gc --dry-run`, `recover
--dry-run`, `verify`, and future `inspect` / `ls` / `diff` / `doctor`) so the
terminal, browser explorer, editor integrations, and coding agents all reason
from the exact same observations without creating or mutating store state.

## Motivation

Every surface built on Loom needs to answer basic read questions before
committing to work: Does a store exist? What does this workspace's `loom.lock`
need, and is it already cached locally? Are any lockfiles unreadable or any
sync journals damaged? What would cleanup or recovery do?

Today, Loom's CLI prints human-only text with no `--json` flag, mixes general
I/O failures with policy/safety refusals under exit code `1`, and leaves each
consumer to scrape stdout or duplicate catalog queries. Even more importantly,
humans and agents collaborate best when both are looking at the exact same
concepts and observations — including explicit uncertainty when a check could
not run or a lockfile on a disconnected drive could not be read.

## Rough Direction

- **Shared Rust inspection API:** Bounded, strictly read-only queries returning
  serializable report structs with typed observations, incomplete-result
  reasons (`checked`, `unreadable`, `absent`, `incompatible`), and structured
  warnings (`LoomWarning`).
- **Workspace-scoped defaults:** Default machine reports scope to the requested
  workspace or reference so an agent or host tool does not receive unrelated
  local paths, projects, or pin names unless it explicitly asks for global
  store state.
- **Versioned `--json` and exit codes:** Every inspection command supports
  `--json` with a single envelope for both success and structured errors
  (`code`, `message`, `help`, affected path/artifact), plus a small exit-code
  table distinguishing general errors, policy/integrity refusals (such as
  `--frozen` drift or `--offline` miss), and ambiguous recovery.
- **Read-only consistency:** Never create store directories, lock files, or
  SQLite/WAL files while inspecting; report absent, incomplete, read-only with
  uncheckpointed WAL, and newer-schema stores explicitly.

## Explicit Boundary

- No second catalog or shadow database.
- No always-running background service or general-purpose RPC protocol.
- No requirement that every reader load or scan the entire store on disk.

## Unresolved Questions

- Should `--json` be a global top-level flag (like `exo3`) or per-command
  (like `locald`)?
- Which exact fields belong in the stable v1 JSON schema vs. staying
  human-only formatting details?
- What is the right query bound for `loom status` on stores with hundreds of
  Tier 3 snapshots so ordinary workspace inspection avoids statting every chunk
  on disk?

