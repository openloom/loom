---
title: Should I Sync My Build Directory?
description: Understand what loom sync replaces, what metadata it ignores or refuses to drop, and when loom ingest is the better choice.
---

`loom sync <dir>` ingests a local directory into `~/.loom/store`, stages an
independent store-backed copy beside `<dir>`, and swaps them in place with a
crash-recoverable journal.

Before running `loom sync` on a directory, know the exact trade it makes:

> **`loom sync` replaces `<dir>` with new files that have the same contents,
> executable bits, and relative symlinks — but new inode identities and new
> modification times.**

## When `loom ingest` is better than `loom sync`

- **Active incremental build directories (`target/`, `build/`, `.next/`):**
  Build systems like Cargo, Make, and Ninja rely on file modification times
  (`mtime`) and inode stability to decide what to recompile. Replacing files in
  place via `loom sync` can invalidate your incremental build cache. If you
  just want a snapshot of a build output without disturbing the live tree, use
  `loom ingest <dir> --name <tag>` instead.
- **Toolchains, fixtures, and static assets you want deduplicated in place:**
  Here `loom sync` shines — after a single atomic swap (via `renameatx_np` on
  macOS, `renameat2` on Linux, or journaled two-step rename on Windows), your
  directory holds ordinary independent files cloned from the store.

## What `loom sync` refuses to touch

Loom never modifies a directory when it finds structural conflicts that cannot
be round-tripped safely — even if you pass `--allow-lossy-metadata`:

- Hardlinked regular files (`nlink > 1`), because replacing one pathname would
  sever its link to the others.
- Special files (FIFOs, sockets, device nodes), `setuid`/`setgid`/`sticky`
  bits, or immutable/append-only flags (`chflags uchg`, Linux `chattr +i/+a`).
- Symlink roots, mount points, network filesystems (NFS/SMB), directories
  overlapping `~/.loom/store`, or any directory containing your current working
  directory (`loom sync .`).
- Any directory that changes while Loom is reading it (Loom aborts and leaves
  your directory untouched).

## Host metadata: ignored vs. refused

| Metadata | Behavior |
| --- | --- |
| Timestamps (`mtime`), `uid`/`gid`, inode numbers, macOS `com.apple.provenance`/`com.apple.macl`, ambient Linux `security.selinux` | Ignored automatically — OS bookkeeping that is not part of portable artifact identity. |
| Security metadata: `com.apple.quarantine`, `security.capability`, other `security.*` xattrs, macOS/POSIX ACLs, and owner-restricted modes (`0600`/`0700`) that would widen under your `umask` | Refused by default. Pass `--allow-lossy-metadata` only if you want Loom to drop them (each drop is logged before staging). |
| Application & desktop metadata: `user.*` xattrs, `com.apple.FinderInfo`, `com.apple.ResourceFork`, Windows alternate data streams | Refused by default; logged and dropped only with `--allow-lossy-metadata`. |

## If power fails mid-sync

Loom commits all chunks, `snapshots/<id>.meta`, and `journal/<op-uuid>.loom-journal`
before moving `<dir>`. Run `loom recover --dry-run` to inspect what happened
without modifying anything, then `loom recover` to finish cleanly. If an
external tool edited the backup during the swap window, Loom keeps every
directory untouched and waits for manual inspection before
`loom recover --ack-manual <op-uuid>`.
