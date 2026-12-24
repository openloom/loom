---
stage: idea
axioms:
  - explicit-durability-boundaries
  - inspection-preserves-state
  - shared-legible-truth
---

# RFC: Workspace Disk Accounting and Interactive Cleanup Previews

## Summary

Redesign `loom status` and cleanup previews around the moment a developer comes
back to their machine after a month and asks where the disk space went —
separating checked-out file size, distinct stored chunks, shared overlap across
workspaces/pins, and what removing one or more roots would actually make
eligible for cleanup.

## Motivation

Shared content-addressed storage breaks naive "size per project" reporting.
Three genuinely different questions get blurred together today:

1. How large are the files if this workspace is checked out?
2. Which stored chunks does this workspace reference, and which other projects
   or pins also depend on them?
3. If I drop protection on project A (or projects A and B together), what
   actually becomes eligible for removal?

If `compiler-main` and `compiler-next` both reference the same `2.4 GiB` SDK
and `300–700 MiB` of distinct fixtures, removing either one makes only its
exclusive fixtures eligible; removing *both* unlocks the `2.4 GiB` SDK.
Fractionally splitting the SDK 50/50 makes a neat pie chart that gives the
wrong answer to both questions. Meanwhile, dumping every Tier 1/2/3 snapshot
globally buries the current workspace and hides drift between `loom.toml`,
`loom.lock`, and cached snapshots.

## Rough Direction

- **Workspace-first default (`loom status`):** When run inside a project with
  `loom.toml` / `loom.lock`, orient on that workspace first: files if checked
  out, distinct stored chunks partitioned cleanly by strongest other holder
  (other projects/pins, cache only, only here), and drift since the lockfile
  changed — with `loom status --all` as the global drill-down.
- **Rigor-faithful overlap visualization:** Represent overlapping chunk sets
  honestly — for example, a disjoint chunk-set incidence matrix in the terminal
  (`● ● ●  1.4 G`, `● ●    2.4 G`, `●      300 M`) whose right column actually
  sums, paired with the same underlying data model in the browser explorer.
- **Interactive "what-if" cleanup preview:** Let the user toggle one or more
  roots (projects, pins, cache bands) and evaluate the **union** of selected
  roots to see what becomes newly eligible, what stays protected and why, and
  what `loom gc` would remove — without modifying lockfiles or deleting files.
- **Truthful retention & pin context:** Surface unreadable/disconnected
  lockfiles explicitly, optional pin reasons (`loom pin --reason "..."`), and
  last recorded checkout age (never claiming a checkout is "unused").

## Explicit Boundary

- No invented fractional allocation of shared chunks to individual projects in
  human disk-cost displays (fractional GDSF stays strictly an internal Tier 3
  eviction heuristic).
- No promise that deleting a chunk blob immediately frees OS blocks when CoW
  checkouts still share those extents.
- No automatic expiration of explicit pins and no background watcher crawling
  user checkouts.

## Unresolved Questions

- How should the incidence matrix cap or group columns when a machine has 15+
  registered workspaces (e.g., top overlaps involving the current workspace)?
- Should the interactive terminal "what-if" mode be an explicit flag
  (`loom status --interactive` / `loom gc --interactive`) or part of a dedicated
  subcommand?
- Does `loom pin --reason` belong in `snapshots/<id>.meta` v1 (optional field)
  or require a `.meta` format bump?

