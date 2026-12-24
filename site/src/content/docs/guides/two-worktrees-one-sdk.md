---
title: Two Worktrees, One SDK
description: Give concurrent Git worktrees independently writable copies of a locked SDK without multiplying downloads or risking store corruption.
---

When two branches — or two coding agents — work in parallel Git worktrees,
both need the same compiler toolchain or test corpus. Sharing one directory via
symlinks or hardlinks breaks the moment one branch patches a header, writes a
cache file, or runs `chmod`. Copying a 3 GiB SDK into every worktree wastes
disk and minutes.

Loom sits in the middle: **one local content-addressed store, independent
ordinary files in each worktree.**

## 1. Lock the SDK once in your repository

Commit `loom.toml` and `loom.lock` alongside your source code:

```toml
# loom.toml
schema = 1

[artifacts.sdk]
platforms = ["linux", "macos", "windows"]
source = { url = "https://releases.example.com/sdk-3.2.tar.zst", sha256 = "sha256:..." }
transforms = [
  { op = "unzstd" },
  { op = "untar" },
  { op = "strip_prefix", prefix = "sdk-3.2" },
]
```

Run `loom lock` once when adding or upgrading the SDK. Loom verifies the
archive, checks that every filename is safe on all declared `platforms` (for
example, catching Windows case collisions like `Include/Foo.h` vs
`include/foo.h` even if you locked on Linux), and writes `loom.lock`.

## 2. Populate two worktrees offline

```sh
# Warm the local store once on this machine
loom fetch --frozen

# Provision worktree A and worktree B with zero network access
loom checkout --manifest ../wt-a/loom.toml --offline --frozen lock:sdk ../wt-a/.tools/sdk
loom checkout --manifest ../wt-b/loom.toml --offline --frozen lock:sdk ../wt-b/.tools/sdk
```

Need only one directory from the SDK? Append `:<subpath>` without unpacking the
rest:

```sh
loom checkout --offline --frozen lock:sdk:include ../wt-a/.tools/headers
```

## 3. What actually happened on disk

- **Independence is guaranteed everywhere:** Edit, delete, or `chmod` any file
  inside `../wt-a/.tools/sdk`. Neither `../wt-b/.tools/sdk` nor `~/.loom/store`
  changes.
- **Single-chunk files clone on CoW volumes:** Files up to 128 KiB (and any
  single-chunk file) use native copy-on-write cloning on APFS, XFS/btrfs, and
  Windows 11 Dev Drive (ReFS), so both worktrees share physical blocks until
  one writes to a file.
- **Multi-chunk files assemble cleanly:** Large files split by FastCDC
  (128 / 512 / 2048 KiB) deduplicate across SDK *versions* in `~/.loom/store`
  and stream-assemble with BLAKE3 verification during checkout.
- **No cleanup hooks needed:** When you delete a Git worktree (`git worktree
  remove`), its checked-out files disappear normally and Loom's next `gc`
  notices the missing `loom.lock` automatically.
