---
title: When to Use Something Else
description: Honest comparison with Nix, Git LFS, Docker layers, package caches, tarballs, and cp -c.
---

Loom solves one specific problem: giving multiple local checkouts their own
independently writable copies of large non-Git file trees, without a daemon.
Keep using existing tools where they are already the better fit.

| If you already use… | Keep using it for… | Where Loom helps |
| --- | --- | --- |
| **Nix** | Full reproducible system/build environments and dependency closures. | Your team wants ordinary writable file trees in normal directories without adopting a full build and environment system. |
| **Git LFS** | Versioning large files tracked directly in Git history with remote Git hosting. | Large inputs do not belong in repository history, are unpacked from archives, or should be shared locally across unrelated repos. |
| **Docker / OCI layers** | Isolated runtime environments with their own OS filesystem and processes. | Your host compiler, IDE, or test runner needs native files on the host filesystem outside a container. |
| **Cargo / pnpm caches** | Ecosystem package resolution, version solving, and language-specific installs. | Large non-package assets (compiler SDKs, test corpora, demo recordings, generated fixtures) sit beside your packages. |
| **A tarball and a checksum** | An occasional one-off download you unpack once. | Multiple worktrees or projects repeatedly unpack the same archive, need subpaths or transforms, or want to track versions and reclaim space cleanly. |
| **`cp -c`, `cp --reflink`, or a shell script** | A single quick local copy on a CoW volume. | Week two, when your script needs to detect a drifted upstream archive, refuse to overwrite a dirty worktree, explain why disk usage grew to 40 GiB, and recreate last week's fixture. |
