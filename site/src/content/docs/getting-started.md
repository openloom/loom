---
title: First Five Minutes
description: Try independent checkouts, edits, verification, and declarative recipes with zero network access.
---

You can try Loom in an isolated directory without touching `~/.loom` or
connecting to the network.

## 1. Independent checkouts from a local directory

```sh
mkdir loom-demo && cd loom-demo
export LOOM_STORE="$PWD/store"

mkdir fixture
printf 'original\n' > fixture/sample.txt

loom ingest fixture --name baseline
loom checkout pin:baseline attempt-a
loom checkout pin:baseline attempt-b
```

Now modify one checkout and compare it with the other:

```sh
printf 'changed\n' > attempt-a/sample.txt

cat attempt-a/sample.txt   # changed
cat attempt-b/sample.txt   # original
loom verify
loom status --all
```

`attempt-a` and `attempt-b` are ordinary directories. On APFS (macOS), XFS/btrfs
(Linux), or Windows 11 Dev Drive (ReFS), single-chunk files share physical
extents until you write to them; on ext4 or NTFS, Loom streams verified copies
automatically. Either way, editing `attempt-a` cannot alter `attempt-b` or the
store.

## 2. Declare, lock, and materialize an archive recipe

Create a small archive and a `loom.toml` manifest next to it:

```sh
mkdir -p fixtures/src
printf 'hello from corpus\n' > fixtures/src/data.txt
tar -czf fixtures/corpus.tar.gz -C fixtures src
```

```toml
# loom.toml
schema = 1

[artifacts.corpus]
platforms = ["linux", "macos", "windows"]
source = { path = "fixtures/corpus.tar.gz" }
transforms = [
  { op = "gunzip" },
  { op = "untar" },
  { op = "strip_prefix", prefix = "src" },
]
```

Resolve and lock the recipe, then check it out offline:

```sh
loom lock
loom fetch --frozen
loom checkout --offline --frozen lock:corpus ./test-input
```

A subtle detail worth noticing on your first run: `loom lock` already cached
`corpus` in your local store while computing its canonical tree digest, so
`loom fetch --frozen` reports `[hit]` immediately on the same machine. Point
`LOOM_STORE` at a fresh directory and run `loom fetch --frozen` again to see
cold acquisition verified against `loom.lock`.

If you edit `loom.toml` (for example, changing `strip_prefix`) without running
`loom lock`, `--frozen` refuses to continue instead of silently checking out a
mismatched tree.
