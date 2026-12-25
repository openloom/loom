use std::fs;
use std::path::Path;

use loom::accounting::{AnalysisOptions, RetentionAnalysis, RootId};
use loom::catalog::{Catalog, SCHEMA_USER_VERSION, StorePaths, detect_volume_root, rebuild_catalog};
use loom::diag::WarningCollector;
use loom::inspect::{ArtifactDriftState, StatusOptions, inspect_status};
use loom::meta::{META_VERSION_V1, META_VERSION_V2, validate_pin_reason};
use loom::ops::{ingest_directory, ingest_directory_with_reason, pin_artifact_with_reason};
use loom::retention::{LockOptions, lock_manifest};
use loom::tui::format_realization_steps;
use rusqlite::params;
use serde_json::Value;

fn loom_cmd(store: &Path) -> assert_cmd::Command {
    let mut cmd = assert_cmd::cargo::cargo_bin_cmd!("loom");
    cmd.arg("--store").arg(store);
    cmd
}

fn parse_json(out: &std::process::Output) -> Value {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.is_empty(),
        "expected empty stderr in --json mode, got:\n{stderr}\nstdout:\n{stdout}"
    );
    serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("invalid JSON on stdout: {e}\nstdout:\n{stdout}")
    })
}

fn deterministic_bytes(seed: u8, len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(len);
    let mut x = seed.wrapping_add(17);
    for i in 0..len {
        x = x.wrapping_mul(31).wrapping_add((i & 0xff) as u8).wrapping_add(seed);
        v.push(x);
    }
    v
}

#[test]
fn e1_exact_set_theoretic_partitions_union_drop_and_incidence_matrix() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let paths = StorePaths::from_root(store.clone());

    // Build shared + exclusive deterministic blobs so FastCDC/whole-file chunks overlap cleanly.
    let shared_all = deterministic_bytes(1, 32 * 1024); // shared by ws1, ws2, pin
    let shared_ws = deterministic_bytes(2, 48 * 1024); // shared ONLY by ws1 & ws2
    let shared_cache = deterministic_bytes(3, 24 * 1024); // shared ONLY by ws1 & cache
    let only_ws1 = deterministic_bytes(4, 16 * 1024);
    let only_ws2 = deterministic_bytes(5, 20 * 1024);
    let only_pin = deterministic_bytes(6, 12 * 1024);
    let only_cache = deterministic_bytes(7, 18 * 1024);

    // 1. Tier 1 pin (`release-pin`): shared_all + only_pin
    let pin_dir = tmp.path().join("pin-src");
    fs::create_dir_all(&pin_dir).unwrap();
    fs::write(pin_dir.join("core.bin"), &shared_all).unwrap();
    fs::write(pin_dir.join("old.bin"), &only_pin).unwrap();
    ingest_directory_with_reason(
        &paths,
        &pin_dir,
        Some("release-pin"),
        Some("offline bisect #4812"),
    )
    .unwrap();

    // 2. Tier 3 unnamed cache snapshot: shared_cache + only_cache
    let cache_dir = tmp.path().join("cache-src");
    fs::create_dir_all(&cache_dir).unwrap();
    fs::write(cache_dir.join("shared-c.bin"), &shared_cache).unwrap();
    fs::write(cache_dir.join("only-c.bin"), &only_cache).unwrap();
    ingest_directory(&paths, &cache_dir, None).unwrap();

    // 3. Workspace 1 (`compiler-main`): artifacts referencing shared_all, shared_ws, shared_cache, only_ws1
    let ws1 = tmp.path().join("compiler-main");
    fs::create_dir_all(ws1.join("a")).unwrap();
    fs::write(ws1.join("a/core.bin"), &shared_all).unwrap();
    fs::write(ws1.join("a/sdk.bin"), &shared_ws).unwrap();
    fs::write(ws1.join("a/sc.bin"), &shared_cache).unwrap();
    fs::write(ws1.join("a/w1.bin"), &only_ws1).unwrap();
    fs::write(
        ws1.join("loom.toml"),
        r#"schema = 1
[artifacts.core]
source = { path = "a/core.bin" }
transforms = [{ op = "raw", filename = "core.bin" }]
[artifacts.sdk]
source = { path = "a/sdk.bin" }
transforms = [{ op = "raw", filename = "sdk.bin" }]
[artifacts.sc]
source = { path = "a/sc.bin" }
transforms = [{ op = "raw", filename = "sc.bin" }]
[artifacts.w1]
source = { path = "a/w1.bin" }
transforms = [{ op = "raw", filename = "w1.bin" }]
"#,
    )
    .unwrap();
    lock_manifest(
        &paths,
        LockOptions {
            manifest_path: Some(ws1.join("loom.toml")),
            ..Default::default()
        },
    )
    .unwrap();

    // 4. Workspace 2 (`compiler-next`): artifacts referencing shared_all, shared_ws, only_ws2
    let ws2 = tmp.path().join("compiler-next");
    fs::create_dir_all(ws2.join("a")).unwrap();
    fs::write(ws2.join("a/core.bin"), &shared_all).unwrap();
    fs::write(ws2.join("a/sdk.bin"), &shared_ws).unwrap();
    fs::write(ws2.join("a/w2.bin"), &only_ws2).unwrap();
    fs::write(
        ws2.join("loom.toml"),
        r#"schema = 1
[artifacts.core]
source = { path = "a/core.bin" }
transforms = [{ op = "raw", filename = "core.bin" }]
[artifacts.sdk]
source = { path = "a/sdk.bin" }
transforms = [{ op = "raw", filename = "sdk.bin" }]
[artifacts.w2]
source = { path = "a/w2.bin" }
transforms = [{ op = "raw", filename = "w2.bin" }]
"#,
    )
    .unwrap();
    lock_manifest(
        &paths,
        LockOptions {
            manifest_path: Some(ws2.join("loom.toml")),
            ..Default::default()
        },
    )
    .unwrap();

    let warnings = WarningCollector::new();
    let analysis = RetentionAnalysis::load(&paths, AnalysisOptions::default(), &warnings).unwrap();

    // Partition invariant across EVERY root in all tiers.
    for p in &analysis.pins {
        let pt = p.partition;
        assert_eq!(
            pt.shared_with_protected_bytes + pt.shared_with_cache_only_bytes + pt.exclusive_bytes,
            pt.distinct_chunk_bytes
        );
    }
    for w in &analysis.workspaces {
        let pt = w.partition;
        assert_eq!(
            pt.shared_with_protected_bytes + pt.shared_with_cache_only_bytes + pt.exclusive_bytes,
            pt.distinct_chunk_bytes
        );
    }
    for c in &analysis.cache {
        let pt = c.partition;
        assert_eq!(
            pt.shared_with_protected_bytes + pt.shared_with_cache_only_bytes + pt.exclusive_bytes,
            pt.distinct_chunk_bytes
        );
    }

    let ws1_lock = fs::canonicalize(&ws1).unwrap().join("loom.lock");
    let ws2_lock = fs::canonicalize(&ws2).unwrap().join("loom.lock");
    let ws1_id = RootId::Workspace {
        lockfile_path: ws1_lock.clone(),
    };
    let ws2_id = RootId::Workspace {
        lockfile_path: ws2_lock.clone(),
    };

    // Exact partition of ws1: shared_prot = 32K + 48K = 80K, cache_only = 24K, exclusive = 16K.
    let ws1_part = analysis.partition_for(&ws1_id).unwrap();
    assert_eq!(ws1_part.shared_with_protected_bytes, 80 * 1024);
    assert_eq!(ws1_part.shared_with_cache_only_bytes, 24 * 1024);
    assert_eq!(ws1_part.exclusive_bytes, 16 * 1024);
    assert_eq!(ws1_part.distinct_chunk_bytes, 120 * 1024);

    // Superadditivity of union drop: dropping ws1 + ws2 unlocks the 48 KiB shared ONLY by them!
    let drop1 = analysis.preview_drop(std::slice::from_ref(&ws1_id), false);
    let drop2 = analysis.preview_drop(std::slice::from_ref(&ws2_id), false);
    let drop_both = analysis.preview_drop(&[ws1_id.clone(), ws2_id.clone()], false);
    assert_eq!(drop1.newly_unreachable_bytes, 16 * 1024);
    assert_eq!(drop1.newly_demoted_to_cache_bytes, 24 * 1024);
    assert_eq!(drop2.newly_unreachable_bytes, 20 * 1024);
    assert_eq!(
        drop_both.newly_unreachable_bytes,
        (16 + 20 + 48) * 1024,
        "dropping both workspaces must unlock their shared 48 KiB SDK"
    );
    assert_eq!(drop_both.newly_demoted_to_cache_bytes, 24 * 1024);
    assert_eq!(drop_both.still_protected_bytes, 32 * 1024);
    assert_eq!(drop_both.blocking_protected_roots.len(), 1);

    // With `prune_cache = true`, the 24 KiB demoted + 18 KiB cache-only also become immediately unreachable!
    let drop_both_prune = analysis.preview_drop(&[ws1_id.clone(), ws2_id.clone()], true);
    assert_eq!(
        drop_both_prune.newly_unreachable_bytes,
        (16 + 20 + 48 + 24 + 18) * 1024
    );
    assert_eq!(drop_both_prune.newly_demoted_to_cache_bytes, 0);

    // Incidence matrix exactness invariant at BOTH default cap (6) and narrow cap (3 -> forces `other` rollup!).
    let m6 = analysis.incidence_matrix(Some(&ws1_id), 6);
    assert_eq!(m6.total_chunk_bytes, analysis.catalog_chunk_bytes);
    assert_eq!(
        m6.rows.iter().map(|r| r.chunk_bytes).sum::<u64>(),
        analysis.catalog_chunk_bytes
    );
    assert_eq!(m6.columns[0].label, "compiler-main");

    let m3 = analysis.incidence_matrix(Some(&ws1_id), 3);
    assert_eq!(m3.columns.len(), 3);
    assert_eq!(m3.columns[1].id, "other_protected");
    assert_eq!(m3.columns[2].id, "cache");
    assert_eq!(
        m3.rows.iter().map(|r| r.chunk_bytes).sum::<u64>(),
        analysis.catalog_chunk_bytes
    );

    // CLI `gc --dry-run --what-if-drop ... --json` matches `preview_drop` bit-for-bit!
    let out = loom_cmd(&store)
        .args([
            "gc",
            "--dry-run",
            "--what-if-drop",
            ws1_lock.to_str().unwrap(),
            "--what-if-drop",
            ws2_lock.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v = parse_json(&out);
    assert_eq!(
        v["data"]["what_if_preview"]["newly_unreachable_bytes"],
        (16 + 20 + 48) * 1024
    );
    assert_eq!(
        v["data"]["what_if_preview"]["newly_demoted_to_cache_bytes"],
        24 * 1024
    );

    // Pure realization-steps formatter produces auditable non-destructive commands.
    let steps = format_realization_steps(&analysis, &[ws1_id, ws2_id], false);
    assert!(steps.contains("no changes were made"));
    assert!(steps.contains("loom gc"));
    assert!(steps.contains("--prune-cache"));
}

#[test]
fn e2_schema_v1_to_v2_migration_and_selective_meta_v1_v2_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("v1-store");
    let paths = StorePaths::from_root(store.clone());
    paths.ensure_layout().unwrap();

    // 1. Construct a genuine schema v1 catalog (without `pins.reason` or `lockfile_roots.volume_root`).
    {
        let conn = rusqlite::Connection::open(&paths.catalog_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE objects (kind INTEGER NOT NULL, digest BLOB NOT NULL, bytes BLOB NOT NULL, PRIMARY KEY (kind, digest));
             CREATE TABLE tree_edges (parent_kind INTEGER NOT NULL, parent_digest BLOB NOT NULL, entry_name TEXT NOT NULL, child_kind INTEGER NOT NULL, child_digest BLOB, PRIMARY KEY (parent_kind, parent_digest, entry_name));
             CREATE TABLE map_chunks (map_kind INTEGER NOT NULL, map_digest BLOB NOT NULL, seq INTEGER NOT NULL, chunk_digest BLOB NOT NULL, length INTEGER NOT NULL, PRIMARY KEY (map_kind, map_digest, seq));
             CREATE TABLE chunk_map_index (file_digest BLOB NOT NULL, profile_id INTEGER NOT NULL, map_kind INTEGER NOT NULL, map_digest BLOB NOT NULL, PRIMARY KEY (file_digest, profile_id));
             CREATE TABLE snapshots (snapshot_id TEXT PRIMARY KEY, root_tree_kind INTEGER NOT NULL, root_tree_digest BLOB NOT NULL, origin TEXT NOT NULL, created_at INTEGER NOT NULL, logical_bytes INTEGER NOT NULL, recipe_digest BLOB, source_summary TEXT);
             CREATE TABLE snapshot_maps (snapshot_id TEXT NOT NULL, file_digest BLOB NOT NULL, map_kind INTEGER NOT NULL, map_digest BLOB NOT NULL, PRIMARY KEY (snapshot_id, file_digest));
             CREATE TABLE pins (pin_id INTEGER PRIMARY KEY AUTOINCREMENT, snapshot_id TEXT NOT NULL, name TEXT UNIQUE, state TEXT NOT NULL, op_uuid TEXT, pinned_at INTEGER NOT NULL);
             CREATE TABLE lockfile_roots (lockfile_path TEXT NOT NULL, artifact_name TEXT NOT NULL, snapshot_id TEXT NOT NULL, tree_kind INTEGER NOT NULL, tree_digest BLOB NOT NULL, recipe_digest BLOB NOT NULL, last_seen_at INTEGER NOT NULL, PRIMARY KEY (lockfile_path, artifact_name));
             CREATE TABLE usage (snapshot_id TEXT PRIMARY KEY, last_used_at INTEGER NOT NULL, use_count INTEGER NOT NULL DEFAULT 0, decayed_freq REAL NOT NULL DEFAULT 0.0, acquisition_cost REAL NOT NULL DEFAULT 1.0);
             PRAGMA user_version = 1;",
        )
        .unwrap();
    }

    // Read-only inspection succeeds on v1 WITHOUT migrating (`user_version` stays 1!).
    let warnings = WarningCollector::new();
    let out = inspect_status(
        &paths,
        &StatusOptions {
            all: true,
            start_dir: Some(tmp.path().to_path_buf()),
            ..Default::default()
        },
        &warnings,
    )
    .unwrap();
    assert_eq!(out.data.store.schema_version, Some(1));
    {
        let conn = rusqlite::Connection::open(&paths.catalog_path).unwrap();
        let ver: i32 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0)).unwrap();
        assert_eq!(ver, 1, "read-only open must never mutate schema version");
    }

    // Writable open migrates cleanly to SCHEMA_USER_VERSION (2).
    {
        let cat = Catalog::open_writable(&paths.catalog_path).unwrap();
        assert_eq!(cat.schema_version(), SCHEMA_USER_VERSION);
    }

    // 2. Selective `.meta` encoding: no reason -> META_VERSION_V1; with reason -> META_VERSION_V2.
    let src1 = tmp.path().join("src1");
    let src2 = tmp.path().join("src2");
    fs::create_dir_all(&src1).unwrap();
    fs::create_dir_all(&src2).unwrap();
    fs::write(src1.join("a.txt"), b"no-reason-payload").unwrap();
    fs::write(src2.join("b.txt"), b"with-reason-payload").unwrap();

    let r1 = ingest_directory(&paths, &src1, Some("plain-pin")).unwrap();
    let meta1_bytes = fs::read(paths.snapshots_dir.join(format!("{}.meta", r1.snapshot_id))).unwrap();
    assert_eq!(meta1_bytes[4], META_VERSION_V1);

    let r2 = ingest_directory_with_reason(
        &paths,
        &src2,
        Some("reason-pin"),
        Some("  keep for customer bisect #99  "),
    )
    .unwrap();
    let meta2_bytes = fs::read(paths.snapshots_dir.join(format!("{}.meta", r2.snapshot_id))).unwrap();
    assert_eq!(meta2_bytes[4], META_VERSION_V2);

    // `catalog rebuild` preserves the normalized pin reason from `.meta` v2!
    let lock = paths.acquire_exclusive().unwrap();
    rebuild_catalog(&paths, &lock).unwrap();
    drop(lock);

    let cat = Catalog::open_readonly_consistent(&paths.catalog_path)
        .unwrap()
        .unwrap();
    let p_plain = cat.get_active_pin_by_name("plain-pin").unwrap().unwrap();
    assert_eq!(p_plain.reason, None);
    let p_reason = cat.get_active_pin_by_name("reason-pin").unwrap().unwrap();
    assert_eq!(
        p_reason.reason.as_deref(),
        Some("keep for customer bisect #99")
    );

    // Validation rules for pin reasons.
    assert!(validate_pin_reason("   ").is_err());
    assert!(validate_pin_reason("bad\nnewline").is_err());
    assert!(validate_pin_reason(&"x".repeat(513)).is_err());
    assert!(ingest_directory_with_reason(&paths, &src1, None, Some("orphan reason")).is_err());
}

#[test]
fn e3_e4_unmounted_volume_partial_staleness_drift_unpin_dry_run_and_non_tty_guard() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let paths = StorePaths::from_root(store.clone());

    // Verify `detect_volume_root` heuristics across OS path formats.
    assert_eq!(
        detect_volume_root(Path::new("/Volumes/ClientSSD/proj/loom.lock")).as_deref(),
        Some("/Volumes/ClientSSD")
    );
    assert_eq!(
        detect_volume_root(Path::new("/mnt/archive/proj/loom.lock")).as_deref(),
        Some("/mnt/archive")
    );
    assert_eq!(
        detect_volume_root(Path::new(r"E:\work\proj\loom.lock")).as_deref(),
        Some(r"E:\")
    );
    assert_eq!(detect_volume_root(Path::new("/Users/dev/proj/loom.lock")), None);

    // Create workspace with 2 artifacts (`a` and `b`), lock both, then test partial staleness & drift.
    let ws = tmp.path().join("proj");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("a.bin"), b"artifact-a-bytes").unwrap();
    fs::write(ws.join("b.bin"), b"artifact-b-bytes").unwrap();
    fs::write(
        ws.join("loom.toml"),
        r#"schema = 1
[artifacts.a]
source = { path = "a.bin" }
transforms = [{ op = "raw", filename = "a.bin" }]
[artifacts.b]
source = { path = "b.bin" }
transforms = [{ op = "raw", filename = "b.bin" }]
"#,
    )
    .unwrap();
    lock_manifest(
        &paths,
        LockOptions {
            manifest_path: Some(ws.join("loom.toml")),
            ..Default::default()
        },
    )
    .unwrap();

    // Plant a synthetic `lockfile_roots` row pointing to an unmounted external volume!
    let cat_w = Catalog::open_writable(&paths.catalog_path).unwrap();
    let (some_sid, some_td): (String, Vec<u8>) = cat_w
        .conn()
        .query_row(
            "SELECT snapshot_id, root_tree_digest FROM snapshots LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    cat_w
        .conn()
        .execute(
            "INSERT INTO lockfile_roots (lockfile_path, artifact_name, snapshot_id, tree_kind, tree_digest, recipe_digest, last_seen_at, volume_root)
             VALUES (?1, 'ext', ?2, 1, ?3, ?4, 1700000000, '/Volumes/DefinitelyUnmountedLoomTestVol')",
            params![
                "/Volumes/DefinitelyUnmountedLoomTestVol/repo/loom.lock",
                some_sid,
                some_td,
                vec![0u8; 32]
            ],
        )
        .unwrap();
    drop(cat_w);

    // Simulate partial staleness: remove `b` from `loom.lock` on disk while keeping `a`.
    let lock_text = fs::read_to_string(ws.join("loom.lock")).unwrap();
    let mut parsed_lock: loom::recipe::LoomLock = toml::from_str(&lock_text).unwrap();
    parsed_lock.artifacts.retain(|a| a.name == "a");
    fs::write(ws.join("loom.lock"), toml::to_string_pretty(&parsed_lock).unwrap()).unwrap();

    // Also add an unlocked artifact `c` and drift `a` in `loom.toml`? First test `a` synced + `b` unlocked!
    let warnings = WarningCollector::new();
    let analysis = RetentionAnalysis::load(&paths, AnalysisOptions::default(), &warnings).unwrap();

    let ext_ws = analysis
        .workspaces
        .iter()
        .find(|w| w.lockfile_path.contains("DefinitelyUnmountedLoomTestVol"))
        .expect("unmounted external workspace must be retained");
    assert_eq!(ext_ws.retention, "retained_conservatively");
    assert!(
        ext_ws
            .unreadable_reason
            .as_deref()
            .unwrap_or("")
            .contains("not mounted")
    );

    let local_ws = analysis
        .workspaces
        .iter()
        .find(|w| Path::new(&w.lockfile_path).ends_with(Path::new("proj").join("loom.lock")))
        .expect("local workspace present");
    assert_eq!(local_ws.live_artifact_count, 1);
    assert_eq!(
        local_ws.stale_artifact_count, 1,
        "partial staleness on a live workspace must not be hidden"
    );

    // Verify workspace drift states (`synced`, `unlocked`, `lockfile_drifted`).
    let w_status = inspect_status(
        &paths,
        &StatusOptions {
            start_dir: Some(ws.clone()),
            ..Default::default()
        },
        &WarningCollector::new(),
    )
    .unwrap();
    let arts = &w_status.data.workspace.unwrap().artifacts;
    assert_eq!(
        arts.iter().find(|a| a.name == "a").unwrap().drift_state,
        ArtifactDriftState::Synced
    );
    assert_eq!(
        arts.iter().find(|a| a.name == "b").unwrap().drift_state,
        ArtifactDriftState::Unlocked
    );

    // Pin snapshot `some_sid` with a reason and verify `loom unpin --dry-run --json` reports full chunk impact.
    pin_artifact_with_reason(&paths, &some_sid, Some("audit-pin"), Some("for release audit")).unwrap();
    let unpin_out = loom_cmd(&store)
        .args(["unpin", "audit-pin", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert_eq!(unpin_out.status.code(), Some(0));
    let uv = parse_json(&unpin_out);
    assert_eq!(uv["ok"], true);
    assert_eq!(uv["data"]["dry_run"], true);
    assert_eq!(uv["data"]["reason"], "for release audit");
    assert!(uv["data"]["chunk_impact"].is_object());

    // `loom gc --interactive` in non-TTY (captured stdio) must exit 2 cleanly without mutating anything!
    let tui_out = loom_cmd(&store)
        .args(["gc", "--interactive"])
        .output()
        .unwrap();
    assert_eq!(tui_out.status.code(), Some(2));
}

#[test]
fn per_0005_review_regressions_unreadable_journal_gc_volume_root_sync_reason_and_drift() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("reg-store");
    let paths = StorePaths::from_root(store.clone());

    // 1. `detect_volume_root` must NEVER return the lockfile path itself!
    assert_eq!(detect_volume_root(Path::new("/Volumes/loom.lock")), None);
    assert_eq!(detect_volume_root(Path::new("/mnt/loom.lock")), None);
    assert_eq!(detect_volume_root(Path::new("/media/usb/loom.lock")), None);
    assert_eq!(
        detect_volume_root(Path::new("/media/user/usb/proj/loom.lock")).as_deref(),
        Some("/media/user/usb")
    );
    assert_eq!(
        detect_volume_root(Path::new(r"\\server\share\loom.lock")).as_deref(),
        Some(r"\\server\share")
    );
    assert_eq!(detect_volume_root(Path::new(r"\\server\loom.lock")), None);

    // 2. `sync_directory` validates `--reason` BEFORE creating store or writing blobs!
    let absent_sync_store = tmp.path().join("absent-sync-store");
    let absent_sync_paths = StorePaths::from_root(absent_sync_store.clone());
    let sync_src = tmp.path().join("sync-src");
    fs::create_dir_all(&sync_src).unwrap();
    fs::write(sync_src.join("f.txt"), b"sync-reason-data").unwrap();
    assert!(
        loom::sync::sync_directory(
            &absent_sync_paths,
            &sync_src,
            loom::sync::SyncOptions {
                name: Some("bad-sync".to_owned()),
                reason: Some("bad\nnewline".to_owned()),
                ..Default::default()
            }
        )
        .is_err()
    );
    assert!(
        !absent_sync_store.exists(),
        "invalid --reason must fail before creating store or writing orphan blobs"
    );

    // Valid `sync --name --reason` + State 3a recovery preserves `reason` in SQLite & `.meta`!
    let _ = loom::sync::sync_directory(
        &paths,
        &sync_src,
        loom::sync::SyncOptions {
            name: Some("sync-reason-pin".to_owned()),
            reason: Some("synced build fixture".to_owned()),
            crash_at: Some(loom::sync::CrashPoint::AfterSwapBeforeFinalize),
            ..Default::default()
        },
    );
    loom::sync::recover_command(&paths, false).unwrap();
    let cat = Catalog::open_readonly_consistent(&paths.catalog_path)
        .unwrap()
        .unwrap();
    let synced_pin = cat
        .get_active_pin_by_name("sync-reason-pin")
        .unwrap()
        .unwrap();
    assert_eq!(synced_pin.reason.as_deref(), Some("synced build fixture"));
    drop(cat);

    // 3. Multi-pin on same snapshot: `unpin <pin1> --dry-run` shows `other_active_pins == 1`
    //    and `newly_unreachable_bytes == 0`.
    pin_artifact_with_reason(
        &paths,
        synced_pin.snapshot_id.as_str(),
        Some("second-pin"),
        Some("backup tag"),
    )
    .unwrap();
    let unpin_out = loom_cmd(&store)
        .args(["unpin", "sync-reason-pin", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert_eq!(unpin_out.status.code(), Some(0));
    let uv = parse_json(&unpin_out);
    assert_eq!(uv["data"]["other_active_pins"], 1);
    assert_eq!(uv["data"]["chunk_impact"]["newly_unreachable_bytes"], 0);

    // 4. `loom gc --dry-run --what-if-drop ... --json` with an unreadable sync journal STILL
    //    computes and emits `data` + `what_if_preview` + `blocked_by_unreadable_journals` AND exits 2!
    fs::create_dir_all(&paths.journal_dir).unwrap();
    fs::write(
        paths
            .journal_dir
            .join("01960000-0000-7000-8000-000000000bad.loom-journal"),
        b"corrupt-journal-payload",
    )
    .unwrap();
    let gc_out = loom_cmd(&store)
        .args([
            "gc",
            "--dry-run",
            "--what-if-drop",
            "pin:sync-reason-pin",
            "--what-if-drop",
            "pin:second-pin",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(gc_out.status.code(), Some(2));
    let gv = parse_json(&gc_out);
    assert_eq!(gv["ok"], false);
    assert_eq!(
        gv["data"]["blocked_by_unreadable_journals"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        gv["data"]["what_if_preview"]["newly_unreachable_bytes"]
            .as_u64()
            .unwrap()
            > 0
    );

    // 5. Corrupt `loom.toml` with a valid `loom.lock` classifies locked artifacts as `lockfile_only`
    //    (never falsely `stale_in_lockfile`), and remaining drift states (`lockfile_drifted`, `not_cached`) work.
    let ws = tmp.path().join("drift-ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("x.bin"), b"drift-x").unwrap();
    fs::write(
        ws.join("loom.toml"),
        "schema = 1\n[artifacts.x]\nsource = { path = \"x.bin\" }\ntransforms = [{ op = \"raw\", filename = \"x.bin\" }]\n",
    )
    .unwrap();
    // Remove corrupt journal so `lock_manifest` can run cleanly.
    fs::remove_file(
        paths
            .journal_dir
            .join("01960000-0000-7000-8000-000000000bad.loom-journal"),
    )
    .unwrap();
    lock_manifest(
        &paths,
        LockOptions {
            manifest_path: Some(ws.join("loom.toml")),
            ..Default::default()
        },
    )
    .unwrap();

    // Break `loom.toml` -> `x` must classify as `lockfile_only`, NOT `stale_in_lockfile`.
    fs::write(ws.join("loom.toml"), "broken [[[").unwrap();
    let st = inspect_status(
        &paths,
        &StatusOptions {
            start_dir: Some(ws.clone()),
            ..Default::default()
        },
        &WarningCollector::new(),
    )
    .unwrap();
    assert_eq!(
        st.data.workspace.unwrap().artifacts[0].drift_state,
        ArtifactDriftState::LockfileOnly
    );

    // Change `loom.toml` transform -> `lockfile_drifted`.
    fs::write(
        ws.join("loom.toml"),
        "schema = 1\n[artifacts.x]\nsource = { path = \"x.bin\" }\ntransforms = [{ op = \"raw\", filename = \"renamed.bin\" }]\n",
    )
    .unwrap();
    let st = inspect_status(
        &paths,
        &StatusOptions {
            start_dir: Some(ws),
            ..Default::default()
        },
        &WarningCollector::new(),
    )
    .unwrap();
    assert_eq!(
        st.data.workspace.unwrap().artifacts[0].drift_state,
        ArtifactDriftState::LockfileDrifted
    );
}
