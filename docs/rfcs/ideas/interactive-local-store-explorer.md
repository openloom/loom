---
stage: idea
axioms:
  - inspection-preserves-state
  - shared-legible-truth
  - portability-and-reality-first
---

# RFC: Interactive Local Store Explorer

## Summary

Provide a bundled, daemonless browser explorer (`loom explore`) that turns
Loom's storage, diff, and recovery models into direct-manipulation visual
instruments — sharing the same rigor-faithful representations as the public
documentation specimens while reading the user's own local store on demand.

## Motivation

Some questions are genuinely easier to understand spatially than in linear
terminal scrollback: how overlapping projects share gigabytes of chunks, why
selecting a second workspace suddenly unlocks `2.4 GiB` for cleanup, where
FastCDC resynchronizes across two versions of a binary, or which directory is
sitting in `.loom-backup-...` after an interrupted sync.

Following Terry Tao's observation that rigorous expertise should shape
approachable intuitions rather than dumbing them down, a carefully designed
browser instrument can make Loom's exact storage model immediately legible to a
newcomer while remaining completely honest for a systems engineer — with clean
typography, stable spatial positions, and zero "boxes in boxes" dashboard
clutter.

## Rough Direction

- **Four core instruments built on the shared inspection model:**
  1. *Shared disk-space measure & "what-if" selector:* Single persistent
     retention bar (`protected by projects` | `pinned` | `cache`) + typographic
     workspace list that highlights shared regions in place as you toggle
     selections.
  2. *Independent files & CoW extent specimen:* Edit a byte in Checkout A and
     observe extent privacy on CoW vs. copy vs. hardlink aliasing, including
     single-chunk vs. multi-chunk assembly.
  3. *Dual-tree artifact diff & FastCDC chunk visualizer:* Synchronized trees
     with folded unchanged branches and offset/reuse inspection for changed
     binaries.
  4. *Interrupted sync timeline:* Scrubbable 5-step filesystem state diagram
     driven by real journal/recovery states.
- **Daemonless delivery progression:**
  - Start with a self-contained static HTML export from a consistent store
    snapshot (`loom explore --export <file.html>` or temp file opened in the
    browser) — zero servers, trivial to share or embed in docs.
  - Evaluate an explicitly invoked, short-lived loopback server (`loom explore`,
    like `cut-studio studio`, exiting with the session) only where live
    drilling into large trees or re-reading after CLI actions proves an export
    too limiting.
- **Deep links:** Address a specific workspace, artifact, or diff directly so
  CLI commands, editors, or Workbench can open the exact view needed.

## Explicit Boundary

- The CLI and Rust library remain 100% self-sufficient; no web-only
  maintenance operations.
- No permanent background daemon, no hosted upload of local catalogs, and no
  runtime dependency on `locald`.
- Simulated filesystem models must be labeled honestly when the OS does not
  expose live extent allocation.

## Unresolved Questions

- How much of the visual UI can live as one shared static bundle used by both
  hosted docs specimens and local `loom explore`?
- What store size makes a single static HTML snapshot slow enough to warrant
  short-lived loopback on-demand tree loading?
- Should `loom explore` stay strictly read-only (emitting exact copyable CLI
  commands like `loom unpin ...` / `loom gc`), or ever trigger mutations with
  explicit confirmation?

