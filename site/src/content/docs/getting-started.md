---
title: First Five Minutes
description: Try independent checkouts, edits, verification, and a locked tarball without touching ~/.loom or the network.
---

Try Loom in a temporary directory without touching `~/.loom` or connecting to
the network.

## 1. Check out two independent copies of a directory

```sh
mkdir loom-demo && cd loom-demo
export LOOM_STORE="$PWD/store"

mkdir -p sdk/include
printf '#define MAX 320\n' > sdk/include/limits.h

loom ingest sdk --name sdk-19.1
loom checkout pin:sdk-19.1 main-wt
loom checkout pin:sdk-19.1 feature-wt
```

Edit the header in `feature-wt` and compare it with `main-wt`:

```sh
printf '#define MAX 999\n' > feature-wt/include/limits.h

cat feature-wt/include/limits.h   # #define MAX 999
cat main-wt/include/limits.h      # #define MAX 320
loom verify
loom status --all
```

Both checkouts are ordinary directories. On APFS (macOS), XFS/btrfs (Linux),
and Windows 11 Dev Drive (ReFS), single-chunk files share physical disk blocks
until you edit one; on ext4 or NTFS, Loom copies and verifies them
automatically. Either way, editing `feature-wt` cannot change `main-wt` or the
store.

## 2. Lock a tarball and check it out offline

Pack a small tarball and point `loom.toml` at it:

```sh
mkdir -p release/llvm-19.1/include
printf '#define MAX 320\n' > release/llvm-19.1/include/limits.h
tar -czf release/llvm-19.1.tar.gz -C release llvm-19.1
```

```toml
# loom.toml
schema = 1

[artifacts.llvm]
platforms = ["linux", "macos", "windows"]
source = { path = "release/llvm-19.1.tar.gz" }
transforms = [
  { op = "gunzip" },
  { op = "untar" },
  { op = "strip_prefix", prefix = "llvm-19.1" },
]
```

Lock the archive, then check it out offline into a working directory:

```sh
loom lock
loom fetch --frozen
loom checkout --offline --frozen lock:llvm .tools/llvm
```

Because `loom lock` cached the unpacked tree while computing its digest,
`loom fetch --frozen` hits the local store immediately (`[hit]`). Point
`LOOM_STORE` at an empty directory and re-run `loom fetch --frozen` to watch a
cold machine unpack and verify the archive against `loom.lock`.

If someone edits `loom.toml` (for example, changing `strip_prefix`) without
re-running `loom lock`, `--frozen` exits with status `2` instead of silently
checking out a mismatched tree.
