---
stage: idea
axioms:
  - independence-over-aliasing
  - portability-and-reality-first
  - shared-legible-truth
---

# RFC: Preparing Independent Project Workspaces

## Summary

Explore a project-scoped preparation and readiness contract on top of locked
Loom artifacts so Git worktrees, cross-machine agent delegations (such as
Workbench / Glade Board between Mac and Windows), local services, and reusable
fixture workspaces can check artifact warmth and materialize independent
working copies cleanly without duplicating ad-hoc glue.

## Motivation

Git worktrees isolate source code well, but real development and cross-machine
delegation still hit constant papercuts around everything *outside* Git: large
SDKs, compiled toolchains, test corpora, demo recordings, search indexes, and
reproducible fixtures. Today every consumer has to answer the same questions
by hand:

- Which machine already has these locked artifacts cached offline, and what
  would a cold worker have to download?
- Where inside a fresh worktree should each locked artifact be materialized?
- What should happen if one destination already exists or fails halfway?
- How do we record which exact non-Git tree digests a test run or delegated
  attempt actually used?

## Rough Direction

- **Start with real dogfooding experiments first:** Run focused standalone
  experiments (a cross-machine Workbench/Board worktree check, a fixture fork
  workflow, and a Cut Studio / `locald` trial) using existing `loom` flags
  (`--offline`, `--frozen`, `--manifest`) before adding any new manifest
  syntax.
- **Promote only shared missing primitives:** If two or more real consumers
  need the same capability — such as a machine-readable readiness check
  (`cached` vs. `download_bytes` vs. `platform_unsupported`), optional
  declarative destination hints, or a structured multi-artifact preparation
  plan with clear partial-failure reporting — standardize just that primitive.
- **Keep standalone tools standalone:** Small workflow tools (worktree
  provisioner, fixture forker, binary release comparator, cross-machine handoff
  helper) can live as focused tools on top of Loom rather than bloating Loom's
  core subcommands.

## Explicit Boundary

- Loom does not run arbitrary setup scripts or build hooks.
- Loom does not manage Git branches/worktrees, schedule agents, replace
  language package managers, or own the lifetime of a consumer's working
  directory.
- A local `snap_...` ID is never treated as a cross-machine transport;
  cross-machine sharing happens through portable recipes (`loom.toml` /
  `loom.lock`) or explicit archive/bundle handoff verified by `TreeDigest`.

## Unresolved Questions

- Which exact cross-machine Workbench / Glade Board friction points are solved
  today by `loom fetch --frozen` + `loom checkout --offline --frozen`, and
  which actually need a new Loom primitive (e.g., an explicit archive/bundle
  export-import or readiness summary)?
- Should destination paths ever live in `loom.toml` (e.g. optional
  `default_path`), or stay owned by the calling tool/project?
- Does sandboxed agent execution (where `~/.loom/store` sits outside the
  workspace sandbox) need a thin read/action stdio MCP wrapper, or is
  host-side preparation before sandbox start cleaner?

