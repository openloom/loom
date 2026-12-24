use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use std::time::Instant;

use loom::blob::{BlobStore, CloneOutcome, LooseBlobStore, SmallBlobsStore};
use loom::chunker::{ChunkProfileParams, chunk_and_store_file_with_profile};
use loom::wire::{ChunkMap, FileDigest};

fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        out.push((x >> 33) as u8);
    }
    out
}

/// Measure real allocated disk bytes (`st_blocks * 512`) and inode/file count recursively.
fn dir_disk_stats(root: &Path) -> (u64, u64, u64) {
    let mut alloc_bytes = 0u64;
    let mut logical_bytes = 0u64;
    let mut inodes = 0u64;

    fn walk(dir: &Path, alloc: &mut u64, logical: &mut u64, inodes: &mut u64) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            *inodes += 1;
            if meta.file_type().is_dir() {
                walk(&p, alloc, logical, inodes);
            } else {
                *logical += meta.len();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    *alloc += meta.blocks() * 512;
                }
                #[cfg(not(unix))]
                {
                    *alloc += meta.len();
                }
            }
        }
    }

    walk(root, &mut alloc_bytes, &mut logical_bytes, &mut inodes);
    (alloc_bytes, logical_bytes, inodes)
}

struct Workload {
    name: &'static str,
    v1_files: Vec<(String, Vec<u8>)>,
    v2_files: Vec<(String, Vec<u8>)>,
}

fn load_sample_binary() -> Vec<u8> {
    if let Ok(target_dir) = std::env::var("CARGO_TARGET_DIR")
        && let Ok(bytes) = fs::read(Path::new(&target_dir).join("release/loom"))
    {
        return bytes;
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(profile_dir) = exe.parent().and_then(|p| p.parent())
        && let Ok(bytes) = fs::read(profile_dir.join("loom"))
    {
        return bytes;
    }
    pseudo_random(12 * 1024 * 1024, 0x1111)
}

fn build_workloads() -> Vec<Workload> {
    // 1. Toolchain releases (v1 -> v2): 250 small headers/scripts + compiled binary
    //    (using real release `loom` binary if available, otherwise 12 MiB structured binary).
    let base_bin = load_sample_binary();
    let mut v2_bin = base_bin.clone();
    // Simulate compiler relink: small interior patch + 2 KiB insertion near 1/3 mark.
    let mid = v2_bin.len() / 3;
    v2_bin.splice(mid..mid, pseudo_random(2048, 0x2222));

    let mut tc_v1 = vec![("bin/loom".to_owned(), base_bin.clone())];
    let mut tc_v2 = vec![("bin/loom".to_owned(), v2_bin)];
    for i in 0..250usize {
        let content = pseudo_random(600 + (i * 13) % 3000, 1000 + i as u64);
        tc_v1.push((format!("include/h_{i:03}.h"), content.clone()));
        if i < 225 {
            tc_v2.push((format!("include/h_{i:03}.h"), content));
        } else {
            tc_v2.push((
                format!("include/h_{i:03}.h"),
                pseudo_random(700 + (i * 17) % 3000, 9000 + i as u64),
            ));
        }
    }

    // 2. Small-file dependency upgrade (v1 -> v2): 2,000 tiny source/config files (200 B..3.5 KiB),
    //    85% unchanged across versions — stresses 4 KiB block slack, inodes, and Gate 2 `small_blobs`!
    let mut deps_v1 = Vec::with_capacity(2000);
    let mut deps_v2 = Vec::with_capacity(2000);
    for i in 0..2000usize {
        let data = pseudo_random(200 + (i * 29) % 3300, 20_000 + i as u64);
        deps_v1.push((format!("pkg/mod_{:02}/f_{i:04}.js", i % 20), data.clone()));
        if i < 1700 {
            deps_v2.push((format!("pkg/mod_{:02}/f_{i:04}.js", i % 20), data));
        } else {
            deps_v2.push((
                format!("pkg/mod_{:02}/f_{i:04}.js", i % 20),
                pseudo_random(250 + (i * 31) % 3200, 50_000 + i as u64),
            ));
        }
    }

    // 3. Incremental build output (`target/`-like): 120 small .d/.rmeta + 4 medium 3 MiB .rlib where 1 rebuilds.
    let mut inc_v1 = Vec::new();
    let mut inc_v2 = Vec::new();
    for i in 0..4usize {
        let lib = pseudo_random(3 * 1024 * 1024, 30_000 + i as u64);
        inc_v1.push((format!("deps/libcrate_{i}.rlib"), lib.clone()));
        if i < 3 {
            inc_v2.push((format!("deps/libcrate_{i}.rlib"), lib));
        } else {
            let mut mutated = lib;
            let pos = mutated.len() / 2;
            mutated.splice(pos..pos, pseudo_random(4096, 39_999));
            inc_v2.push((format!("deps/libcrate_{i}.rlib"), mutated));
        }
    }
    for i in 0..120usize {
        let d = pseudo_random(400 + (i * 19) % 2500, 40_000 + i as u64);
        inc_v1.push((format!("deps/meta_{i:03}.d"), d.clone()));
        inc_v2.push((format!("deps/meta_{i:03}.d"), d));
    }

    // 4. Large shifted binary (v1 -> v2): 24 MiB binary with 4 KiB prepend + 1 KiB interior insertion.
    let big_v1 = pseudo_random(24 * 1024 * 1024, 70_000);
    let mut big_v2 = Vec::with_capacity(big_v1.len() + 5120);
    big_v2.extend_from_slice(&pseudo_random(4096, 70_001));
    big_v2.extend_from_slice(&big_v1[..12 * 1024 * 1024]);
    big_v2.extend_from_slice(&pseudo_random(1024, 70_002));
    big_v2.extend_from_slice(&big_v1[12 * 1024 * 1024..]);

    vec![
        Workload {
            name: "1_toolchain",
            v1_files: tc_v1,
            v2_files: tc_v2,
        },
        Workload {
            name: "2_small_deps_2k",
            v1_files: deps_v1,
            v2_files: deps_v2,
        },
        Workload {
            name: "3_incremental_build",
            v1_files: inc_v1,
            v2_files: inc_v2,
        },
        Workload {
            name: "4_shifted_24MiB",
            v1_files: vec![("model.bin".into(), big_v1)],
            v2_files: vec![("model.bin".into(), big_v2)],
        },
    ]
}

fn materialize_maps(
    maps: &[(String, ChunkMap)],
    store: &dyn BlobStore,
    out_dir: &Path,
    allow_cow: bool,
) -> (u128, u64, u64) {
    let t0 = Instant::now();
    let mut cloned = 0u64;
    let mut streamed = 0u64;
    let mut buf = [0u8; 64 * 1024];

    for (rel, map) in maps {
        let dest = out_dir.join(rel);
        if let Some(p) = dest.parent() {
            fs::create_dir_all(p).unwrap();
        }
        if allow_cow
            && map.chunks.len() == 1
            && let Ok(CloneOutcome::Cloned) =
                store.try_clone_into(map.chunks[0].chunk_digest, &dest)
        {
            cloned += 1;
            continue;
        }
        let mut out = File::create(&dest).unwrap();
        for c in &map.chunks {
            let mut r = store.open_read(c.chunk_digest).unwrap();
            loop {
                let n = r.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n]).unwrap();
            }
        }
        streamed += 1;
    }
    (t0.elapsed().as_millis(), cloned, streamed)
}

struct RunMetrics {
    singleton_count: u64,
    v1_new_bytes: u64,
    v2_inc_bytes: u64,
    alloc_b: u64,
    inodes: u64,
    ingest_v1_ms: u128,
    ingest_v2_ms: u128,
    co_cow_ms: u128,
    co_copy_ms: u128,
    gc_ms: u128,
    gc_deleted: usize,
}

fn run_once(w: &Workload, profile: ChunkProfileParams, use_small_blobs: bool) -> RunMetrics {
    let tmp = tempfile::tempdir().unwrap();
    let store_root = tmp.path().join("store");
    fs::create_dir_all(&store_root).unwrap();

    let small_store = if use_small_blobs {
        Some(
            SmallBlobsStore::new(
                store_root.join("chunks"),
                store_root.join("tmp"),
                &store_root.join("small_blobs.sqlite"),
            )
            .unwrap(),
        )
    } else {
        None
    };
    let loose_store = if !use_small_blobs {
        Some(LooseBlobStore::new(store_root.join("chunks"), store_root.join("tmp")).unwrap())
    } else {
        None
    };
    let store: &dyn BlobStore = match (&small_store, &loose_store) {
        (Some(s), None) => s,
        (None, Some(l)) => l,
        _ => unreachable!(),
    };

    let flush_batch = || {
        if let Some(ref s) = small_store {
            s.flush_barrier().unwrap();
        } else {
            loom::fs_meta::sync_dir_barrier(&store_root.join("chunks")).unwrap();
        }
    };

    // Ingest v1 + batch durability barrier
    let t_v1 = Instant::now();
    let mut v1_maps = Vec::with_capacity(w.v1_files.len());
    let mut v1_new_bytes = 0u64;
    let mut singleton_count = 0u64;
    let mut singleton_bytes = 0u64;
    for (rel, data) in &w.v1_files {
        let cf = chunk_and_store_file_with_profile(data.as_slice(), data.len() as u64, store, profile).unwrap();
        v1_new_bytes += cf.new_chunk_bytes;
        if let Some(m) = cf.chunk_map {
            if m.chunks.len() == 1 {
                singleton_count += 1;
                singleton_bytes += m.size;
            }
            v1_maps.push((rel.clone(), m));
        }
    }
    flush_batch();
    let ingest_v1_ms = t_v1.elapsed().as_millis();

    // Ingest v2 + batch durability barrier
    let t_v2 = Instant::now();
    let mut v2_maps = Vec::with_capacity(w.v2_files.len());
    let mut v2_inc_bytes = 0u64;
    let mut v2_reused_bytes = 0u64;
    for (rel, data) in &w.v2_files {
        let cf = chunk_and_store_file_with_profile(data.as_slice(), data.len() as u64, store, profile).unwrap();
        v2_inc_bytes += cf.new_chunk_bytes;
        v2_reused_bytes += cf.reused_chunk_bytes;
        if let Some(m) = cf.chunk_map {
            v2_maps.push((rel.clone(), m));
        }
    }
    flush_batch();
    let ingest_v2_ms = t_v2.elapsed().as_millis();

    let (alloc_b, _log_b, inodes) = dir_disk_stats(&store_root);

    // Checkout v2: APFS CoW vs Forced Copy
    let co_cow_dir = tmp.path().join("co-cow");
    let (co_cow_ms, cow_cloned, cow_streamed) = materialize_maps(&v2_maps, store, &co_cow_dir, true);

    let co_copy_dir = tmp.path().join("co-copy");
    let (co_copy_ms, _, _) = materialize_maps(&v2_maps, store, &co_copy_dir, false);

    // GC sweep simulation: keep v2 chunks, delete v1-only chunks
    let t_gc = Instant::now();
    let v2_chunk_set: HashSet<_> = v2_maps
        .iter()
        .flat_map(|(_, m)| m.chunks.iter().map(|c| c.chunk_digest))
        .collect();
    let mut gc_deleted = 0usize;
    for cd in store.list_all().unwrap() {
        if !v2_chunk_set.contains(&cd) {
            let _ = store.delete(cd).unwrap();
            gc_deleted += 1;
        }
    }
    let gc_ms = t_gc.elapsed().as_millis();

    let _ = (FileDigest::EMPTY, v1_maps.len(), singleton_bytes, v2_reused_bytes, cow_cloned, cow_streamed);
    RunMetrics {
        singleton_count,
        v1_new_bytes,
        v2_inc_bytes,
        alloc_b,
        inodes,
        ingest_v1_ms,
        ingest_v2_ms,
        co_cow_ms,
        co_copy_ms,
        gc_ms,
        gc_deleted,
    }
}

fn median(mut vals: Vec<u128>) -> u128 {
    vals.sort_unstable();
    vals[vals.len() / 2]
}

fn run_single_config(
    w: &Workload,
    label: &str,
    profile: ChunkProfileParams,
    use_small_blobs: bool,
) {
    const ITERS: usize = 3;
    let runs: Vec<RunMetrics> = (0..ITERS)
        .map(|_| run_once(w, profile, use_small_blobs))
        .collect();
    let last = runs.last().unwrap();
    let ingest_v1_ms = median(runs.iter().map(|r| r.ingest_v1_ms).collect());
    let ingest_v2_ms = median(runs.iter().map(|r| r.ingest_v2_ms).collect());
    let co_cow_ms = median(runs.iter().map(|r| r.co_cow_ms).collect());
    let co_copy_ms = median(runs.iter().map(|r| r.co_copy_ms).collect());
    let gc_ms = median(runs.iter().map(|r| r.gc_ms).collect());

    println!(
        "| {:<19} | {:<18} | {:>5}/{:<6} | {:>8.2} MiB | {:>8.2} MiB | {:>8.2} MiB | {:>6} | {:>4}/{:<4} ms | {:>4}/{:<4} ms | {:>3} ms ({:>4}) |",
        w.name,
        label,
        last.singleton_count,
        w.v1_files.len(),
        last.v1_new_bytes as f64 / (1024.0 * 1024.0),
        last.v2_inc_bytes as f64 / (1024.0 * 1024.0),
        last.alloc_b as f64 / (1024.0 * 1024.0),
        last.inodes,
        ingest_v1_ms,
        ingest_v2_ms,
        co_cow_ms,
        co_copy_ms,
        gc_ms,
        last.gc_deleted,
    );
}

fn main() {
    let workloads = build_workloads();

    println!(
        "=== GATE 1: FastCDC Profile Selection (LooseBlobStore, {}/{}) ===",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!(
        "| {:<19} | {:<18} | {:<12} | {:>12} | {:>12} | {:>12} | {:>6} | {:<12} | {:<12} | {:<13} |",
        "Workload",
        "Profile",
        "Singletons",
        "v1 New",
        "v2 Inc New",
        "Store Alloc",
        "Inodes",
        "Ing v1/v2",
        "CO CoW/Copy",
        "GC (del)"
    );
    println!("|{}|", "-".repeat(156));

    let profiles = [
        (
            "64/256/1024 KiB",
            ChunkProfileParams::FastCdcV2020 {
                profile_id: 1,
                min_size: 64 * 1024,
                avg_size: 256 * 1024,
                max_size: 1024 * 1024,
                seed: 0,
            },
        ),
        ("128/512/2048 KiB*", ChunkProfileParams::BASELINE),
        (
            "256/1024/4096 KiB",
            ChunkProfileParams::FastCdcV2020 {
                profile_id: 1,
                min_size: 256 * 1024,
                avg_size: 1024 * 1024,
                max_size: 4096 * 1024,
                seed: 0,
            },
        ),
        (
            "WholeFile CAS",
            ChunkProfileParams::WholeFileControl { profile_id: 99 },
        ),
    ];

    for w in &workloads {
        for &(label, params) in &profiles {
            run_single_config(w, label, params, false);
        }
    }

    println!("\n=== GATE 2: LooseBlobStore vs. SmallBlobsStore (< 4 KiB in SQLite) @ 128/512/2048 KiB ===");
    println!(
        "| {:<19} | {:<18} | {:<12} | {:>12} | {:>12} | {:>12} | {:>6} | {:<12} | {:<12} | {:<13} |",
        "Workload",
        "Backend",
        "Singletons",
        "v1 New",
        "v2 Inc New",
        "Store Alloc",
        "Inodes",
        "Ing v1/v2",
        "CO CoW/Copy",
        "GC (del)"
    );
    println!("|{}|", "-".repeat(156));
    for w in &workloads {
        run_single_config(w, "LooseBlobStore", ChunkProfileParams::BASELINE, false);
        run_single_config(w, "SmallBlobs (<4KiB)", ChunkProfileParams::BASELINE, true);
    }
}
