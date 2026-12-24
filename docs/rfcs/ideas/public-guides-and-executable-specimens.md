---
stage: idea
axioms:
  - shared-legible-truth
  - portability-and-reality-first
---

# RFC: Public Guides and Executable Specimens

## Summary

Invest early during Stage 3 in public-facing documentation authored once and
delivered both as a hosted web site and as an offline version-matched reading
edition (`loom docs`), grounded in runnable specimens and rigor-shaped
interactive studies that teach Loom's mental model on first encounter.

## Motivation

"Portable, daemonless, content-addressable artifact store" describes Loom's
architecture to a systems programmer who already wants one, but it does not
tell a developer who spent yesterday repopulating four Git worktrees why they
should care — or when they should keep using Nix, Git LFS, Docker, Cargo/pnpm
caches, or `cp -c` instead.

Writing the public pitch, first-five-minutes tutorial, and four uncomfortable
operational guides *now* (before freezing Stage 4) acts as a direct design
forcing function: wherever explaining a workflow requires an apology, a long
workaround, or a simplified diagram that contradicts the implementation, we
have uncovered a product bug worth fixing.

## Rough Direction

- **Test two concrete first-encounter pitches:**
  1. *Worktree independence:* Give each worktree its own mutable copy of a
     large SDK without multiplying disk usage or network fetches.
  2. *Non-Git project inputs:* Declare, lock, and materialize the compilers,
     test corpora, and archives a repo needs besides Git.
- **Honest comparison up front:** A prominent "Keep using X for… / Where Loom
  helps" page covering Nix, Git LFS, Docker/OCI layers, Cargo/pnpm caches,
  tarballs + checksums, and `cp -c` / shell scripts.
- **Four Stage 3 forcing-function guides:**
  1. *Give two worktrees independent copies of an SDK*
  2. *Why is my Loom store still using 40 GiB?*
  3. *Can I run `loom sync` on my build directory?*
  4. *I upgraded Loom and it can't open my store*
- **Executable specimens & interactive studies:** Tested CLI tutorials (both
  a zero-network local demo and a realistic `loom.toml` archive recipe) paired
  with interactive browser specimens built on real recorded Loom outputs
  (shared storage, CoW independence vs. copy vs. hardlinks, FastCDC vs.
  fixed-size binary chunking, and interrupted sync recovery).
- **Author once, publish twice:** Hosted site (e.g. Astro Starlight on Vercel)
  plus version-matched offline local docs via `loom docs`, keeping public
  guides, exact reference (`docs/canon/`), and historical rationale
  (`docs/rfcs/`) distinct.

## Explicit Boundary

- Do not build a general documentation framework or bundle site authoring
  tooling into the `loom` binary.
- Editorial copy and guide revisions never require an RFC; an RFC covers only
  durable contracts (such as `loom docs` delivery and executable-specimen CI
  verification).

## Unresolved Questions

- Should `loom docs` serve an embedded static site on ephemeral loopback (like
  `locald` / `cut-studio studio`), open a local static bundle directly, or
  support both?
- Which of the two opening pitches resonates better in real developer
  walkthroughs and positioning research?
- How should interactive specimens share data structures with `loom explore`
  so hosted demos and local store inspection stay visually and conceptually
  identical?

