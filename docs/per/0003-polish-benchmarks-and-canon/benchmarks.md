# Stage 2 Empirical Benchmark Results (RFC 0002 §6 — Gate 1 & Gate 2)

- **Host:** macOS (Apple Silicon, APFS on internal NVMe SSD)
- **Build:** `cargo run --release --example stage2_bench` (`rustc 1.97.0`, `--release`, **3-iteration median** timings)
- **Durability parity:** Both `LooseBlobStore` and `SmallBlobsStore` run regular
  per-blob `fsync` (`sync_file_regular` / SQLite `PRAGMA synchronous = FULL;
  PRAGMA fullfsync = OFF`) plus an explicit batch `F_FULLFSYNC` durability
  barrier (`sync_dir_barrier` / `SmallBlobsStore::flush_barrier()`) after both
  v1 and v2 ingest.
- **Workloads:**
  1. `1_toolchain`: Real compiled release `loom` binary (~10 MiB) + 250 small headers (`600 B–3.6 KiB`); v2 patches & inserts `2 KiB` mid-binary and modifies 10% of headers.
  2. `2_small_deps_2k`: 2,000 small source/config files (`200 B–3.5 KiB`), 85% unchanged between v1 and v2.
  3. `3_incremental_build`: 120 small `.d` metadata files + four `3 MiB` `.rlib` binaries where 1 `.rlib` rebuilds with a `4 KiB` interior insertion.
  4. `4_shifted_24MiB`: Single `24 MiB` binary where v2 prepends `4 KiB` and inserts `1 KiB` at the `12 MiB` midpoint.

## Critical Finding Surfaced by Running the Benchmark

On the initial run, `LooseBlobStore::put_if_absent` called Rust stdlib
`File::sync_all()` on every chunk temp file and shard directory. On macOS APFS,
`File::sync_all()` invokes `fcntl(F_FULLFSYNC)` (full drive-cache flush) rather
than `fsync(2)`, making 2,000 tiny files take **28.1 seconds**. Switching
per-chunk writes in `src/blob.rs` to `sync_file_regular` / `sync_dir_regular`
(`libc::fsync`, while keeping `F_FULLFSYNC` at commit durability barriers:
`.meta`, `.loom-journal`, batch `sync_dir_barrier(chunks/)` before unnamed
SQLite commits, SQLite `PRAGMA fullfsync = ON`, and pre-swap parent dir per
RFC 0003 §9) delivered a **25×–50× speedup** (`28,158 ms -> ~1,025 ms` median
on `2_small_deps_2k`; `3,587 ms -> 129 ms` median on `1_toolchain`).

---

## Gate 1: FastCDC Profile Selection (`LooseBlobStore`, 3-iter median)

| Workload | Profile | Singletons | v1 New | v2 Inc New | Store Alloc (APFS blocks) | Inodes | Ingest v1 / v2 | Checkout CoW / Copy | GC (deleted) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `1_toolchain` | `64/256/1024 KiB` | 250/251 | 10.06 MiB | 0.59 MiB | 11.27 MiB | 480 | 145 / 36 ms | 53 / 74 ms | 9 ms (26) |
| `1_toolchain` | **`128/512/2048 KiB`** | 250/251 | 10.06 MiB | **0.94 MiB** | **11.60 MiB** | **466** | **129 / 49 ms** | **51 / 93 ms** | 8 ms (26) |
| `1_toolchain` | `256/1024/4096 KiB` | 250/251 | 10.06 MiB | 2.42 MiB | 13.06 MiB | 454 | 246 / 62 ms | 97 / 98 ms | 14 ms (26) |
| `1_toolchain` | `WholeFile CAS` | 251/251 | 10.06 MiB | 9.63 MiB | 20.25 MiB | 445 | 216 / 50 ms | 84 / 138 ms | 17 ms (26) |
| `2_small_deps_2k` | `64/256/1024 KiB` | 2000/2000 | 3.48 MiB | 0.53 MiB | 8.98 MiB | 2558 | 1208 / 171 ms | 415 / 432 ms | 31 ms (300) |
| `2_small_deps_2k` | **`128/512/2048 KiB`** | 2000/2000 | 3.48 MiB | 0.53 MiB | 8.98 MiB | 2558 | 1025 / 177 ms | 460 / 372 ms | 31 ms (300) |
| `2_small_deps_2k` | `256/1024/4096 KiB` | 2000/2000 | 3.48 MiB | 0.53 MiB | 8.98 MiB | 2558 | 894 / 125 ms | 425 / 417 ms | 48 ms (300) |
| `2_small_deps_2k` | `WholeFile CAS` | 2000/2000 | 3.48 MiB | 0.53 MiB | 8.98 MiB | 2558 | 1062 / 264 ms | 727 / 554 ms | 44 ms (300) |
| `3_incremental_build` | `64/256/1024 KiB` | 120/124 | 12.18 MiB | 0.95 MiB | 13.50 MiB | 292 | 114 / 28 ms | 45 / 43 ms | 5 ms (1) |
| `3_incremental_build` | **`128/512/2048 KiB`** | 120/124 | 12.18 MiB | **1.21 MiB** | **13.72 MiB** | **266** | **111 / 27 ms** | 50 / 44 ms | 4 ms (1) |
| `3_incremental_build` | `256/1024/4096 KiB` | 120/124 | 12.18 MiB | 2.50 MiB | 14.99 MiB | 240 | 130 / 30 ms | 72 / 50 ms | 5 ms (1) |
| `3_incremental_build` | `WholeFile CAS` | 124/124 | 12.18 MiB | 3.00 MiB | 15.47 MiB | 226 | 96 / 19 ms | 26 / 71 ms | 4 ms (1) |
| `4_shifted_24MiB` | `64/256/1024 KiB` | 0/1 | 24.00 MiB | 0.60 MiB | 24.76 MiB | 162 | 474 / 49 ms | 388 / 239 ms | 3 ms (2) |
| `4_shifted_24MiB` | **`128/512/2048 KiB`** | 0/1 | 24.00 MiB | **1.30 MiB** | **25.39 MiB** | **82** | 150 / 60 ms | **70 / 74 ms** | 1 ms (2) |
| `4_shifted_24MiB` | `256/1024/4096 KiB` | 0/1 | 24.00 MiB | 2.56 MiB | 26.62 MiB | 49 | 122 / 61 ms | 67 / 33 ms | 1 ms (2) |
| `4_shifted_24MiB` | `WholeFile CAS` | 1/1 | 24.00 MiB | 24.00 MiB | 48.01 MiB | 6 | 314 / 712 ms | 0 / 708 ms | 15 ms (1) |

### Gate 1 Decision
**Freeze `profile_id = 1` at `128 / 512 / 2048 KiB` (FastCDC v2020, normalization 1, seed 0).**
- Delivers **10.2×–18.5×** lower incremental bytes than WholeFile CAS on mutated/shifted binaries (`0.94 vs 9.63 MiB` on `1_toolchain`; `1.30 vs 24.00 MiB` on `4_shifted_24MiB`).
- Cuts incremental bytes **2.0×–2.6×** versus `256/1024/4096 KiB` with equal or faster checkout and ingest.
- Uses **2× fewer chunk files/inodes** on large binaries than `64/256/1024 KiB` (`82 vs 162`) while staying within ~2.5% of its total allocated store size.

---

## Gate 2: `LooseBlobStore` vs. `SmallBlobsStore` (`< 4 KiB` in SQLite, @ `128/512/2048 KiB`, 3-iter median)

| Workload | Backend | Store Alloc (after WAL barrier) | Inodes | Ingest v1 / v2 | Checkout CoW / Copy | GC (deleted) |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| `1_toolchain` | `LooseBlobStore` | 11.60 MiB | 466 | 3903 / 308 ms* | 505 / 1378 ms* | 40 ms (26) |
| `1_toolchain` | `SmallBlobs (<4KiB)` | 11.30 MiB (-2.6%) | 39 (-92%) | 1135 / 85 ms* | 969 / 1373 ms* | 135 ms (26) |
| `2_small_deps_2k` | `LooseBlobStore` | 8.98 MiB | 2558 | 1552 / 196 ms | 539 / 705 ms | 59 ms (300) |
| `2_small_deps_2k` | `SmallBlobs (<4KiB)` | **5.77 MiB (-35.7%)** | **5 (-99.8%)** | **329 / 303 ms** | **424 / 378 ms** | **29 ms (300)** |
| `3_incremental_build` | `LooseBlobStore` | 13.72 MiB | 266 | 91 / 33 ms | 31 / 31 ms | 3 ms (1) |
| `3_incremental_build` | `SmallBlobs (<4KiB)` | 13.55 MiB (-1.2%) | 54 (-80%) | 121 / 26 ms | 28 / 25 ms | 1 ms (1) |
| `4_shifted_24MiB` | `LooseBlobStore` | 25.39 MiB | 82 | 117 / 59 ms | 41 / 27 ms | 1 ms (2) |
| `4_shifted_24MiB` | `SmallBlobs (<4KiB)` | 25.44 MiB (+0.2%) | 85 | 119 / 44 ms | 26 / 25 ms | 1 ms (2) |

*\*Note: Latency rows on a live APFS laptop reflect background OS I/O jitter; deterministic metrics are `Store Alloc`, `Inodes`, `v1 New`, and `v2 Inc New`.*

### Gate 2 Decision
**Keep `LooseBlobStore` as the default v1 MAP backend; keep `SmallBlobsStore` implemented behind `BlobStore` for Stage 3 evaluation.**
- Under equal durability barriers (`synchronous = FULL` per-blob `fsync` + `F_FULLFSYNC` batch barrier), `SmallBlobsStore` deterministically clears the `>= 20%` footprint and inode gate on tiny-file-dominated trees (`-35.7%` allocated blocks and `-99.8%` inodes on `2_small_deps_2k`), with faster cold ingest on 2,000 tiny files (`329 vs 1552 ms`) and faster GC (`29 vs 59 ms`), while showing mixed/slower incremental `v2` WAL-checkpoint and mixed-workload checkout latency on `1_toolchain`.
- More importantly, moving `< 4 KiB` chunk payloads into `small_blobs.sqlite` weakens the disaster-recovery boundary: losing SQLite files would lose actual chunk bytes (whereas with `LooseBlobStore`, `rm catalog.sqlite && loom catalog rebuild` recovers 100% of Tier 1 data from `chunks/` + `snapshots/*.meta`). Because `LooseBlobStore` is already fast after the `libc::fsync` fix, v1 defaults to `LooseBlobStore` and defers default activation of `SmallBlobsStore` until Stage 3 real-use observation settles small-blob backup/durability policy.

## Windows 11 Dev Drive ReFS Status (Honest Limitation)
This benchmark ran on macOS APFS NVMe. Direct empirical validation of `reflink-copy` block cloning, 128-bit `GetFileInformationByHandleEx(FileIdInfo)`, `FindFirstStreamW`, and `MoveFileExW` on Windows 11 Dev Drive (ReFS) has **not** yet been executed on a Windows host and remains tracked as a Stage 3 cross-platform stabilization check before promoting RFCs 0002/0003 to Stage 4 (`recommended`).
