use std::fs;
use std::path::Path;

use assert_cmd::Command;
use loom::blob::{BlobStore, LooseBlobStore};
use loom::catalog::{Catalog, StorePaths, rebuild_catalog};
use loom::error::LoomError;
use loom::journal::{list_journal_files, read_journal_file};
use loom::ops::{
    CheckoutOptions, checkout, gc_store, ingest_directory, pin_artifact, unpin_artifact,
    verify_store,
};
use loom::sync::{
    CrashPoint, RecoveryAction, SyncOptions, ack_manual_recovery, recover_command, sync_directory,
};
use loom::wire::{KIND_TREE, TreeEntryKind};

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

fn create_sample_workspace(dir: &Path, seed: u64) {
    fs::create_dir_all(dir.join("bin")).unwrap();
    fs::create_dir_all(dir.join("lib")).unwrap();
    fs::write(dir.join("README.md"), b"# Sample Loom Artifact\n").unwrap();
    fs::write(dir.join("empty.txt"), b"").unwrap();
    let script = dir.join("bin/clang");
    fs::write(&script, b"#!/bin/sh\necho clang\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("clang", dir.join("bin/cc")).unwrap();
    }
    // Multi-chunk 2.4 MiB binary in lib/
    fs::write(dir.join("lib/libcore.a"), pseudo_random(2_400_000, seed)).unwrap();
}

fn assert_sample_workspace_matches(dir: &Path, seed: u64) {
    assert_eq!(
        fs::read(dir.join("README.md")).unwrap(),
        b"# Sample Loom Artifact\n"
    );
    assert_eq!(fs::read(dir.join("empty.txt")).unwrap(), b"");
    assert_eq!(
        fs::read(dir.join("bin/clang")).unwrap(),
        b"#!/bin/sh\necho clang\n"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::symlink_metadata(dir.join("bin/clang"))
            .unwrap()
            .permissions()
            .mode();
        assert_ne!(mode & 0o100, 0, "clang must preserve executable bit");
        let link_target = fs::read_link(dir.join("bin/cc")).unwrap();
        assert_eq!(link_target.to_str().unwrap(), "clang");
    }
    assert_eq!(
        fs::read(dir.join("lib/libcore.a")).unwrap(),
        pseudo_random(2_400_000, seed)
    );
}

#[test]
fn e1_e2_ingest_checkout_subtree_cow_isolation_and_corruption_detection() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = StorePaths::from_root(tmp.path().join("store"));
    let src = tmp.path().join("src");
    create_sample_workspace(&src, 42);

    let ing = ingest_directory(&paths, &src, Some("sdk-1")).unwrap();
    assert_eq!(ing.files, 4);
    assert_eq!(ing.pin_name.as_deref(), Some("sdk-1"));
    assert!(ing.new_chunk_bytes > 2_400_000);

    // Full checkout
    let out1 = tmp.path().join("out1");
    let co1 = checkout(&paths, "sdk-1", &out1, CheckoutOptions::default()).unwrap();
    assert_sample_workspace_matches(&out1, 42);
    assert_eq!(co1.assembled_files, 1);
    assert_eq!(co1.empty_files, 1);
    #[cfg(target_os = "macos")]
    assert_eq!(co1.cloned_files, 2, "single-chunk files should CoW-clone on APFS");

    // Sibling checkout + mutation isolation
    let out2 = tmp.path().join("out2");
    checkout(&paths, "pin:sdk-1", &out2, CheckoutOptions::default()).unwrap();
    fs::write(out1.join("README.md"), b"MUTATED OUT1").unwrap();
    assert_eq!(
        fs::read(out2.join("README.md")).unwrap(),
        b"# Sample Loom Artifact\n"
    );

    // Single-file checkout & refusal on pre-existing directory
    let single_file = tmp.path().join("clang-only");
    checkout(&paths, "sdk-1:/bin/clang", &single_file, CheckoutOptions::default()).unwrap();
    assert_eq!(fs::read(&single_file).unwrap(), b"#!/bin/sh\necho clang\n");
    let pre_dir = tmp.path().join("existing-dir");
    fs::create_dir(&pre_dir).unwrap();
    assert!(matches!(
        checkout(&paths, "sdk-1:bin/clang", &pre_dir, CheckoutOptions::default()),
        Err(LoomError::TargetExists { .. })
    ));

    // Bare symlink checkout MUST fail closed
    #[cfg(unix)]
    assert!(matches!(
        checkout(&paths, "sdk-1:bin/cc", &tmp.path().join("bare-link"), CheckoutOptions::default()),
        Err(LoomError::BareSymlinkCheckout { .. })
    ));

    // Verify store passes cleanly
    let vr = verify_store(&paths).unwrap();
    assert!(vr.objects_checked >= 4);
    assert!(vr.chunks_checked >= 2);
    assert_eq!(vr.meta_files_checked, 1);

    // Prove subtree checkout NEVER reads untouched sibling `lib/` Tree object!
    {
        let cat = Catalog::open_writable(&paths.catalog_path).unwrap();
        let root_tree = cat.get_tree(ing.root_tree_digest).unwrap().unwrap();
        let lib_digest = match &root_tree.find_entry("lib").unwrap().kind {
            TreeEntryKind::Directory { tree_digest } => *tree_digest,
            _ => panic!("expected lib dir"),
        };
        // Temporarily corrupt `lib` Tree bytes in SQLite; checking out `:/bin` must still succeed!
        cat.conn()
            .execute(
                "UPDATE objects SET bytes = X'0000' WHERE kind = ?1 AND digest = ?2",
                rusqlite::params![KIND_TREE, lib_digest.as_bytes().as_slice()],
            )
            .unwrap();
        let bin_out = tmp.path().join("bin-only");
        checkout(&paths, "sdk-1:/bin", &bin_out, CheckoutOptions::default()).unwrap();
        assert_eq!(
            fs::read(bin_out.join("clang")).unwrap(),
            b"#!/bin/sh\necho clang\n"
        );
    }

    // Corrupt a chunk on disk and verify `verify_store` and `checkout --verify` catch it!
    let blob_store = LooseBlobStore::open_readonly(paths.chunks_dir.clone(), paths.tmp_dir.clone());
    let first_chunk = blob_store.list_all().unwrap()[0];
    let hex = first_chunk.to_hex();
    let chunk_path = paths.chunks_dir.join(&hex[..2]).join(&hex);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&chunk_path, fs::Permissions::from_mode(0o644)).unwrap();
    }
    #[cfg(not(unix))]
    {
        let mut perms = fs::metadata(&chunk_path).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        fs::set_permissions(&chunk_path, perms).unwrap();
    }
    let mut bytes = fs::read(&chunk_path).unwrap();
    bytes[0] ^= 0xff;
    fs::write(&chunk_path, bytes).unwrap();
    assert!(verify_store(&paths).is_err());
}

#[test]
fn e3_sync_preconditions_three_class_metadata_and_quiescence() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = StorePaths::from_root(tmp.path().join("store"));
    let ws = tmp.path().join("workspace");
    create_sample_workspace(&ws, 77);

    // 1. Named sync succeeds (AtomicExchange on macOS APFS)
    let r = sync_directory(
        &paths,
        &ws,
        SyncOptions {
            name: Some("synced-v1".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_sample_workspace_matches(&ws, 77);
    #[cfg(target_os = "macos")]
    assert_eq!(r.swap_strategy, loom::journal::SwapStrategy::AtomicExchange);
    assert!(paths.snapshots_dir.join(format!("{}.meta", r.snapshot_id)).exists());

    // 2. Unnamed sync removes temporary `.meta` upon clean completion
    let r2 = sync_directory(&paths, &ws, SyncOptions::default()).unwrap();
    assert_sample_workspace_matches(&ws, 77);
    assert!(!paths.snapshots_dir.join(format!("{}.meta", r2.snapshot_id)).exists());
    assert!(list_journal_files(&paths.journal_dir).unwrap().is_empty());

    // 3. Quiescence violation aborts before swap, keeps user edit, releases reserved pin!
    let ws_q = tmp.path().join("quiesce");
    create_sample_workspace(&ws_q, 99);
    let err = sync_directory(
        &paths,
        &ws_q,
        SyncOptions {
            name: Some("retryable-tag".into()),
            before_final_rescan: Some(Box::new(|dir| {
                fs::write(dir.join("README.md"), b"CONCURRENT USER EDIT").unwrap();
            })),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(matches!(err, LoomError::QuiescenceViolation { .. }));
    assert_eq!(
        fs::read(ws_q.join("README.md")).unwrap(),
        b"CONCURRENT USER EDIT"
    );
    // Tag was cleanly released so retrying with the exact same `--name` succeeds!
    let retry = sync_directory(
        &paths,
        &ws_q,
        SyncOptions {
            name: Some("retryable-tag".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(retry.pin_name.as_deref(), Some("retryable-tag"));

    // 4. Three-class host metadata checks (Class 2/3 rejected by default, allowed with --allow-lossy-metadata)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ws_meta = tmp.path().join("meta-check");
        fs::create_dir_all(&ws_meta).unwrap();
        let secret = ws_meta.join("secret.txt");
        fs::write(&secret, b"top secret").unwrap();
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();

        // Owner-restricted 0o600 rejected by default
        assert!(matches!(
            sync_directory(&paths, &ws_meta, SyncOptions::default()),
            Err(LoomError::SyncPrecondition { .. })
        ));
        // Accepted with `--allow-lossy-metadata`
        let res = sync_directory(
            &paths,
            &ws_meta,
            SyncOptions {
                allow_lossy_metadata: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(res.dropped_metadata_count >= 1);

        // Class 3 xattr (`user.loom_test`) & Class 2 (`com.apple.quarantine`) rejected by default
        let xfile = ws_meta.join("xattr.txt");
        fs::write(&xfile, b"payload").unwrap();
        if xattr::set(&xfile, "user.loom_test", b"val").is_ok() {
            assert!(matches!(
                sync_directory(&paths, &ws_meta, SyncOptions::default()),
                Err(LoomError::SyncPrecondition { .. })
            ));
            let res_x = sync_directory(
                &paths,
                &ws_meta,
                SyncOptions {
                    allow_lossy_metadata: true,
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(res_x.dropped_metadata_count >= 1);
        }

        // Structural impossibility: hardlinked regular file rejected EVEN WITH `--allow-lossy-metadata`!
        let ws_hl = tmp.path().join("hardlink-dir");
        fs::create_dir_all(&ws_hl).unwrap();
        fs::write(ws_hl.join("a.txt"), b"shared").unwrap();
        fs::hard_link(ws_hl.join("a.txt"), ws_hl.join("b.txt")).unwrap();
        assert!(matches!(
            sync_directory(
                &paths,
                &ws_hl,
                SyncOptions {
                    allow_lossy_metadata: true,
                    ..Default::default()
                },
            ),
            Err(LoomError::SyncPrecondition { .. })
        ));
    }
}

#[test]
fn e4_crash_point_recovery_across_all_boundaries_and_post_swap_edits() {
    let points_atomic = [
        CrashPoint::AfterChunks,
        CrashPoint::AfterMeta,
        CrashPoint::AfterJournalPreparing,
        CrashPoint::AfterDbCommit,
        CrashPoint::MidStaging,
        CrashPoint::AfterStaged,
        CrashPoint::AfterSwapBeforeFinalize,
        CrashPoint::AfterFinalizeBeforeBackupDelete,
        CrashPoint::MidBackupDelete,
    ];
    let points_two_rename = [
        CrashPoint::AfterDbCommit,
        CrashPoint::MidStaging,
        CrashPoint::AfterStaged,
        CrashPoint::AfterOrigToBackup,
        CrashPoint::AfterSwapBeforeFinalize,
        CrashPoint::AfterFinalizeBeforeBackupDelete,
        CrashPoint::MidBackupDelete,
    ];

    for (force_two_rename, points) in [
        (false, points_atomic.as_slice()),
        (true, points_two_rename.as_slice()),
    ] {
        for &cp in points {
            for named in [true, false] {
                let tmp = tempfile::tempdir().unwrap();
                let paths = StorePaths::from_root(tmp.path().join("store"));
                let ws = tmp.path().join("ws");
                create_sample_workspace(&ws, 123);

                let tag = if named {
                    Some("crash-tag".to_owned())
                } else {
                    None
                };
                let err = sync_directory(
                    &paths,
                    &ws,
                    SyncOptions {
                        name: tag.clone(),
                        force_two_rename,
                        crash_at: Some(cp),
                        ..Default::default()
                    },
                )
                .unwrap_err();
                assert!(matches!(err, LoomError::InjectedCrash(_)));

                // Recover cleanly!
                let actions = recover_command(&paths, false).unwrap();
                for a in &actions {
                    assert!(
                        !matches!(a, RecoveryAction::Ambiguous { .. }),
                        "unexpected State 4 at {cp:?} (force_two_rename={force_two_rename}, named={named}): {a:?}"
                    );
                }

                // Directory contents MUST survive bit-for-bit, and zero journals remain!
                assert_sample_workspace_matches(&ws, 123);
                assert!(list_journal_files(&paths.journal_dir).unwrap().is_empty());

                // No leaked sibling `.loom-stage-*` or `.loom-backup-*` directories in parent!
                for entry in fs::read_dir(tmp.path()).unwrap() {
                    let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                    assert!(
                        !name.starts_with(".loom-"),
                        "leaked sibling `{name}` at {cp:?}"
                    );
                }

                // Verify store integrity after every recovery
                verify_store(&paths).unwrap();
            }
        }
    }

    // Post-swap user edit test: crash right after swap (`phase = "swapped"`), user edits `<dir>`,
    // recovery MUST finalize cleanly (State 3a) and preserve user's new file without false State 4!
    {
        let tmp = tempfile::tempdir().unwrap();
        let paths = StorePaths::from_root(tmp.path().join("store"));
        let ws = tmp.path().join("ws-post-edit");
        create_sample_workspace(&ws, 321);

        let err = sync_directory(
            &paths,
            &ws,
            SyncOptions {
                name: Some("post-edit-tag".into()),
                crash_at: Some(CrashPoint::AfterSwapBeforeFinalize),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(err, LoomError::InjectedCrash(_)));

        // User/Spotlight writes a file inside `<dir>` BEFORE recovery runs!
        fs::write(ws.join("user-post-swap.txt"), b"must survive").unwrap();

        let actions = recover_command(&paths, false).unwrap();
        assert!(matches!(
            actions.as_slice(),
            [RecoveryAction::FinalizedInstalledStage { .. }]
        ));
        assert_eq!(
            fs::read(ws.join("user-post-swap.txt")).unwrap(),
            b"must survive"
        );
        // Active pin was finalized!
        let cat = Catalog::open_writable(&paths.catalog_path).unwrap();
        assert!(cat.get_active_pin_by_name("post-edit-tag").unwrap().is_some());
    }

    // State 4 (Ambiguous) external interference + locked reserved_tag + `--ack-manual`
    {
        let tmp = tempfile::tempdir().unwrap();
        let paths = StorePaths::from_root(tmp.path().join("store"));
        let ws = tmp.path().join("ws-ambig");
        create_sample_workspace(&ws, 555);

        let err = sync_directory(
            &paths,
            &ws,
            SyncOptions {
                name: Some("locked-v1".into()),
                force_two_rename: true,
                crash_at: Some(CrashPoint::AfterOrigToBackup),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(err, LoomError::InjectedCrash(_)));

        let jfiles = list_journal_files(&paths.journal_dir).unwrap();
        assert_eq!(jfiles.len(), 1);
        let j = read_journal_file(&jfiles[0]).unwrap();

        // External interference: someone creates a brand-new unrelated directory at `<dir>`!
        fs::create_dir(&ws).unwrap();
        fs::write(ws.join("intruder.txt"), b"new data").unwrap();

        let actions = recover_command(&paths, false).unwrap();
        assert!(matches!(
            actions.as_slice(),
            [RecoveryAction::Ambiguous { .. }]
        ));

        // Everything preserved untouched, journal still present, and `locked-v1` stays locked!
        assert_eq!(fs::read(ws.join("intruder.txt")).unwrap(), b"new data");
        assert!(j.backup_path().exists());
        assert!(jfiles[0].exists());
        let cat = Catalog::open_writable(&paths.catalog_path).unwrap();
        assert!(cat.pin_name_is_taken("locked-v1").unwrap());
        drop(cat);

        // Dismiss via `ack_manual_recovery` -> clears journal, releases reserved pin, cleans temp `.meta`!
        ack_manual_recovery(&paths, &j.op_uuid).unwrap();
        assert!(list_journal_files(&paths.journal_dir).unwrap().is_empty());
        assert!(!paths.snapshots_dir.join(format!("{}.meta", j.snapshot_id)).exists());
        let cat = Catalog::open_writable(&paths.catalog_path).unwrap();
        assert!(!cat.pin_name_is_taken("locked-v1").unwrap());
    }
}

#[test]
fn e5_empty_db_catalog_rebuild_preserves_multi_pin_and_state4_reserved_tag() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = StorePaths::from_root(tmp.path().join("store"));
    let src = tmp.path().join("src");
    create_sample_workspace(&src, 888);

    // Multi-pin snapshot, then unpin one tag -> must NOT resurrect on rebuild!
    let ing = ingest_directory(&paths, &src, Some("pin-a")).unwrap();
    pin_artifact(&paths, ing.snapshot_id.as_str(), Some("pin-b")).unwrap();
    unpin_artifact(&paths, "pin-a").unwrap();

    // Also create a State 4 sync with reserved tag `s4-tag`
    let ws = tmp.path().join("ws-s4");
    create_sample_workspace(&ws, 889);
    let _ = sync_directory(
        &paths,
        &ws,
        SyncOptions {
            name: Some("s4-tag".into()),
            force_two_rename: true,
            crash_at: Some(CrashPoint::AfterOrigToBackup),
            ..Default::default()
        },
    )
    .unwrap_err();
    fs::create_dir(&ws).unwrap(); // trigger State 4

    // Wipe `catalog.sqlite` (+ WAL/SHM) completely!
    fs::remove_file(&paths.catalog_path).unwrap();
    let _ = fs::remove_file(format!("{}-wal", paths.catalog_path.display()));
    let _ = fs::remove_file(format!("{}-shm", paths.catalog_path.display()));

    let lock = paths.acquire_exclusive().unwrap();
    let report = rebuild_catalog(&paths, &lock).unwrap();
    drop(lock);
    assert_eq!(report.snapshots_restored, 2);
    assert_eq!(report.pins_restored, 1);
    assert_eq!(report.reserved_pins_replayed, 1);

    let cat = Catalog::open_writable(&paths.catalog_path).unwrap();
    assert!(cat.get_active_pin_by_name("pin-b").unwrap().is_some());
    assert!(cat.get_active_pin_by_name("pin-a").unwrap().is_none(), "unpinned tag must not resurrect");
    assert!(cat.pin_name_is_taken("s4-tag").unwrap(), "State 4 reserved pin must survive DB wipe");
    // Verify `chunk_map_index` AND full Dir/File/Symlink `tree_edges` were rebuilt!
    let cmi_count: i64 = cat
        .conn()
        .query_row("SELECT COUNT(*) FROM chunk_map_index", [], |r| r.get(0))
        .unwrap();
    assert!(cmi_count > 0);
    let te_dirs: i64 = cat
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM tree_edges WHERE child_kind = 1 AND child_digest IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let te_files: i64 = cat
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM tree_edges WHERE child_kind = 2 AND child_digest IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(te_dirs >= 2);
    assert!(te_files >= 4);
    #[cfg(unix)]
    {
        let te_symlinks: i64 = cat
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM tree_edges WHERE child_kind = 3 AND child_digest IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(te_symlinks >= 1);
    }
    drop(cat);

    // Dismiss State 4 journal so normal verify/checkout run without State 4 blocking
    let j = read_journal_file(&list_journal_files(&paths.journal_dir).unwrap()[0]).unwrap();
    ack_manual_recovery(&paths, &j.op_uuid).unwrap();
    verify_store(&paths).unwrap();

    let restored = tmp.path().join("restored");
    checkout(&paths, "pin-b", &restored, CheckoutOptions::default()).unwrap();
    assert_sample_workspace_matches(&restored, 888);
}

#[test]
fn e6_gc_preserves_pins_sweeps_chunk_map_index_and_reconciles_meta() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = StorePaths::from_root(tmp.path().join("store"));

    let keep_dir = tmp.path().join("keep");
    create_sample_workspace(&keep_dir, 1001);
    let drop_dir = tmp.path().join("drop");
    create_sample_workspace(&drop_dir, 2002);

    let keep = ingest_directory(&paths, &keep_dir, Some("keep-v1")).unwrap();
    let dropped = ingest_directory(&paths, &drop_dir, None).unwrap();

    let dry = gc_store(&paths, true).unwrap();
    assert_eq!(dry.snapshots_removed, 1);
    assert!(dry.chunks_removed >= 1);

    let real = gc_store(&paths, false).unwrap();
    assert_eq!(real.snapshots_removed, 1);
    assert!(real.chunks_removed >= 1);

    // Verify `chunk_map_index` has zero dangling rows referencing deleted objects!
    let cat = Catalog::open_writable(&paths.catalog_path).unwrap();
    let dangling: i64 = cat
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM chunk_map_index c
             WHERE NOT EXISTS (SELECT 1 FROM objects o WHERE o.kind = c.map_kind AND o.digest = c.map_digest)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dangling, 0);
    assert!(cat.get_snapshot(&dropped.snapshot_id).unwrap().is_none());
    assert!(cat.get_snapshot(&keep.snapshot_id).unwrap().is_some());
    // Verify `tree_edges` retains Dir (1), File (2), and Symlink (3 with NULL child_digest)
    // for the surviving pinned snapshot after GC.
    let te_dirs: i64 = cat
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM tree_edges WHERE child_kind = 1 AND child_digest IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let te_files: i64 = cat
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM tree_edges WHERE child_kind = 2 AND child_digest IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(te_dirs >= 1);
    assert!(te_files >= 3);
    #[cfg(unix)]
    {
        let te_symlinks: i64 = cat
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM tree_edges WHERE child_kind = 3 AND child_digest IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(te_symlinks >= 1);
    }
    drop(cat);

    verify_store(&paths).unwrap();

    // Simulate stale interrupted-unpin `.meta` (snapshot exists in SQLite with 0 pins) -> GC cleans it!
    let extra = ingest_directory(&paths, &drop_dir, Some("temp-pin")).unwrap();
    {
        let cat = Catalog::open_writable(&paths.catalog_path).unwrap();
        cat.conn()
            .execute("DELETE FROM pins WHERE name = 'temp-pin'", [])
            .unwrap();
    }
    let gc2 = gc_store(&paths, false).unwrap();
    assert_eq!(gc2.stale_meta_removed, 1);
    assert!(!paths.snapshots_dir.join(format!("{}.meta", extra.snapshot_id)).exists());

    // Simulate unindexed `.meta` (snapshot missing from SQLite) -> GC fails closed!
    let orphan = ingest_directory(&paths, &drop_dir, Some("orphan-pin")).unwrap();
    {
        let cat = Catalog::open_writable(&paths.catalog_path).unwrap();
        cat.conn()
            .execute(
                "DELETE FROM snapshots WHERE snapshot_id = ?1",
                rusqlite::params![orphan.snapshot_id.as_str()],
            )
            .unwrap();
    }
    assert!(matches!(
        gc_store(&paths, false),
        Err(LoomError::UnindexedMeta { .. })
    ));
}

#[test]
fn cli_end_to_end_smoke() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("cli-store");
    let src = tmp.path().join("cli-src");
    create_sample_workspace(&src, 777);

    let bin = || {
        let mut cmd = Command::cargo_bin("loom").unwrap();
        cmd.arg("--store").arg(&store);
        cmd
    };

    bin()
        .args(["ingest", src.to_str().unwrap(), "--name", "cli-v1"])
        .assert()
        .success();

    let out = tmp.path().join("cli-out");
    bin()
        .args(["checkout", "cli-v1", out.to_str().unwrap(), "--verify"])
        .assert()
        .success();
    assert_sample_workspace_matches(&out, 777);

    bin()
        .args(["sync", out.to_str().unwrap(), "--name", "cli-synced"])
        .assert()
        .success();
    assert_sample_workspace_matches(&out, 777);

    bin().arg("verify").assert().success();
    bin().args(["gc", "--dry-run"]).assert().success();
    bin().args(["unpin", "cli-synced"]).assert().success();
    bin().arg("gc").assert().success();
    bin().args(["catalog", "rebuild"]).assert().success();

    // Bare relative checkout target (`out` and single-file `clang`) works from cwd!
    let rel_work = tmp.path().join("rel-work");
    fs::create_dir(&rel_work).unwrap();
    bin()
        .current_dir(&rel_work)
        .args(["checkout", "cli-v1", "rel-out"])
        .assert()
        .success();
    assert_sample_workspace_matches(&rel_work.join("rel-out"), 777);
    bin()
        .current_dir(&rel_work)
        .args(["checkout", "cli-v1:bin/clang", "rel-clang"])
        .assert()
        .success();
    assert_eq!(
        fs::read(rel_work.join("rel-clang")).unwrap(),
        b"#!/bin/sh\necho clang\n"
    );

    // `loom sync .` (CWD inside target) MUST fail closed!
    bin()
        .current_dir(rel_work.join("rel-out"))
        .args(["sync", "."])
        .assert()
        .failure();
}

#[test]
fn review_regressions_edge_cases_and_safety_guards() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = StorePaths::from_root(tmp.path().join("store"));
    let src = tmp.path().join("src");
    create_sample_workspace(&src, 909);

    let ing = ingest_directory(&paths, &src, Some("rev-v1")).unwrap();

    // 1. Ingest rejects overlapping store directory
    assert!(matches!(
        ingest_directory(&paths, &paths.root, None),
        Err(LoomError::Projection { .. })
    ));

    // 2. Corrupting a single-chunk blob is caught by BOTH `verify_store` AND `checkout --verify`!
    let readme_digest = loom::wire::ChunkDigest::of_bytes(b"# Sample Loom Artifact\n");
    let rhex = readme_digest.to_hex();
    let rpath = paths.chunks_dir.join(&rhex[..2]).join(&rhex);
    let orig_readme_bytes = fs::read(&rpath).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&rpath, fs::Permissions::from_mode(0o644)).unwrap();
    }
    #[cfg(not(unix))]
    {
        let mut perms = fs::metadata(&rpath).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        fs::set_permissions(&rpath, perms).unwrap();
    }
    fs::write(&rpath, b"# CORRUPTED README!!!!\n").unwrap();
    assert!(verify_store(&paths).is_err());
    assert!(matches!(
        checkout(
            &paths,
            "rev-v1",
            &tmp.path().join("verify-fail"),
            CheckoutOptions {
                offline: true,
                verify: true,
                ..Default::default()
            }
        ),
        Err(LoomError::DigestMismatch { .. })
    ));

    // 3. Missing chunk blob on disk is caught by BOTH `verify_store` AND `rebuild_catalog`!
    fs::remove_file(&rpath).unwrap();
    assert!(matches!(verify_store(&paths), Err(LoomError::BlobNotFound(_))));
    {
        let lock = paths.acquire_exclusive().unwrap();
        assert!(matches!(
            rebuild_catalog(&paths, &lock),
            Err(LoomError::BlobNotFound(_))
        ));
    }
    // Restore blob
    fs::write(&rpath, &orig_readme_bytes).unwrap();
    verify_store(&paths).unwrap();

    // 4. `CrashPoint::AfterMkdirStageBeforeJournal` recovers cleanly via State 1 (no false State 4)!
    let ws1 = tmp.path().join("ws-mkdir-crash");
    create_sample_workspace(&ws1, 910);
    let err = sync_directory(
        &paths,
        &ws1,
        SyncOptions {
            name: Some("mkdir-tag".into()),
            crash_at: Some(CrashPoint::AfterMkdirStageBeforeJournal),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(matches!(err, LoomError::InjectedCrash(_)));
    let actions = recover_command(&paths, false).unwrap();
    assert!(matches!(
        actions.as_slice(),
        [RecoveryAction::AbortedOriginalIntact { .. }]
    ));
    assert_sample_workspace_matches(&ws1, 910);

    // 5. `CrashPoint::AfterSwapBeforeJournalUpdate` (stale `phase = "staged"`) + post-swap edit
    //    recovers cleanly via State 3a (no false State 4)!
    let ws2 = tmp.path().join("ws-stale-phase");
    create_sample_workspace(&ws2, 911);
    let err2 = sync_directory(
        &paths,
        &ws2,
        SyncOptions {
            name: Some("stale-phase-tag".into()),
            crash_at: Some(CrashPoint::AfterSwapBeforeJournalUpdate),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(matches!(err2, LoomError::InjectedCrash(_)));
    // User edits `<dir>` while journal still says `phase = "staged"`.
    fs::write(ws2.join("spotlight-edit.txt"), b"ok").unwrap();
    let actions2 = recover_command(&paths, false).unwrap();
    assert!(matches!(
        actions2.as_slice(),
        [RecoveryAction::FinalizedInstalledStage { .. }]
    ));
    assert_eq!(fs::read(ws2.join("spotlight-edit.txt")).unwrap(), b"ok");

    // 6. `ack_manual_recovery` REFUSES States 1-3 and rejects path-traversal `op_uuid`!
    assert!(matches!(
        ack_manual_recovery(&paths, "../evil"),
        Err(LoomError::InvalidIdentifier { .. })
    ));
    let ws3 = tmp.path().join("ws-state2-refuse");
    create_sample_workspace(&ws3, 912);
    let _ = sync_directory(
        &paths,
        &ws3,
        SyncOptions {
            name: Some("state2-tag".into()),
            force_two_rename: true,
            crash_at: Some(CrashPoint::AfterOrigToBackup),
            ..Default::default()
        },
    )
    .unwrap_err();
    let j2 = read_journal_file(&list_journal_files(&paths.journal_dir).unwrap()[0]).unwrap();
    assert!(
        ack_manual_recovery(&paths, &j2.op_uuid).is_err(),
        "--ack-manual must refuse State 2 recoverable journal"
    );
    // Dry-run recover succeeds under LOCK_SH, real recover restores backup cleanly!
    let preview = recover_command(&paths, true).unwrap();
    assert!(matches!(preview.as_slice(), [RecoveryAction::RestoredBackup { .. }]));
    let applied = recover_command(&paths, false).unwrap();
    assert!(matches!(applied.as_slice(), [RecoveryAction::RestoredBackup { .. }]));
    assert_sample_workspace_matches(&ws3, 912);

    // 7. State 3b external interference on `T` triggers State 4 (does NOT silently delete journal)!
    let ws4 = tmp.path().join("ws-s3b-interfere");
    create_sample_workspace(&ws4, 913);
    let _ = sync_directory(
        &paths,
        &ws4,
        SyncOptions {
            name: Some("s3b-tag".into()),
            crash_at: Some(CrashPoint::MidBackupDelete),
            ..Default::default()
        },
    )
    .unwrap_err();
    let j4 = read_journal_file(&list_journal_files(&paths.journal_dir).unwrap()[0]).unwrap();
    // Replace target with an unrelated directory!
    let moved_aside = tmp.path().join("moved-aside");
    fs::rename(&ws4, &moved_aside).unwrap();
    fs::create_dir(&ws4).unwrap();
    let actions4 = recover_command(&paths, false).unwrap();
    assert!(matches!(
        actions4.as_slice(),
        [RecoveryAction::Ambiguous { .. }]
    ));
    ack_manual_recovery(&paths, &j4.op_uuid).unwrap();

    // 8. `0o555` non-writable directory rejected EVEN WITH `--allow-lossy-metadata`, and `0o700`
    //    directory rejected by default!
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ws_ro = tmp.path().join("ws-ro-dir");
        fs::create_dir_all(ws_ro.join("locked")).unwrap();
        fs::write(ws_ro.join("locked/f.txt"), b"x").unwrap();
        fs::set_permissions(ws_ro.join("locked"), fs::Permissions::from_mode(0o555)).unwrap();
        let res = sync_directory(
            &paths,
            &ws_ro,
            SyncOptions {
                allow_lossy_metadata: true,
                ..Default::default()
            },
        );
        // Restore permissions so tempdir cleanup succeeds
        fs::set_permissions(ws_ro.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(res, Err(LoomError::SyncPrecondition { .. })));

        let ws_700 = tmp.path().join("ws-700-dir");
        fs::create_dir_all(ws_700.join("priv")).unwrap();
        fs::set_permissions(ws_700.join("priv"), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(
            sync_directory(&paths, &ws_700, SyncOptions::default()),
            Err(LoomError::SyncPrecondition { .. })
        ));
        sync_directory(
            &paths,
            &ws_700,
            SyncOptions {
                allow_lossy_metadata: true,
                ..Default::default()
            },
        )
        .unwrap();
    }

    // 9. Verify `tree_edges` indexes Dir (1), File (2), AND Symlink (3 with NULL child_digest)
    //    per RFC 0002 §4!
    {
        let cat = Catalog::open_writable(&paths.catalog_path).unwrap();
        let dirs: i64 = cat
            .conn()
            .query_row("SELECT COUNT(*) FROM tree_edges WHERE child_kind = 1 AND child_digest IS NOT NULL", [], |r| r.get(0))
            .unwrap();
        let files: i64 = cat
            .conn()
            .query_row("SELECT COUNT(*) FROM tree_edges WHERE child_kind = 2 AND child_digest IS NOT NULL", [], |r| r.get(0))
            .unwrap();
        assert!(dirs >= 2);
        assert!(files >= 4);
        #[cfg(unix)]
        {
            let symlinks: i64 = cat
                .conn()
                .query_row("SELECT COUNT(*) FROM tree_edges WHERE child_kind = 3 AND child_digest IS NULL", [], |r| r.get(0))
                .unwrap();
            assert!(symlinks >= 1);
        }
    }
    assert!(!ing.snapshot_id.as_str().is_empty());
}

#[test]
fn per_0004_non_creating_reads_preview_safety_and_warnings() {
    use std::sync::{Arc, Mutex};

    let tmp = tempfile::tempdir().unwrap();
    let absent_store = tmp.path().join("never-created-store");

    let bin = || {
        let mut cmd = assert_cmd::cargo::cargo_bin_cmd!("loom");
        cmd.arg("--store").arg(&absent_store);
        cmd
    };

    // 1. Inspection and preview commands MUST NOT create a missing store directory or files.
    let status_out = bin().arg("status").output().unwrap();
    assert!(status_out.status.success());
    assert!(
        !absent_store.exists(),
        "`loom status` must not create an absent store"
    );

    let gc_dry_out = bin().args(["gc", "--dry-run"]).output().unwrap();
    assert!(gc_dry_out.status.success());
    let gc_stdout = String::from_utf8_lossy(&gc_dry_out.stdout);
    assert!(gc_stdout.contains("would be pruned"));
    assert!(gc_stdout.contains("would evict"));
    assert!(gc_stdout.contains("Would remove"));
    assert!(
        !absent_store.exists(),
        "`loom gc --dry-run` must not create an absent store"
    );

    let rec_dry_out = bin().args(["recover", "--dry-run"]).output().unwrap();
    assert!(rec_dry_out.status.success());
    assert!(
        !absent_store.exists(),
        "`loom recover --dry-run` must not create an absent store"
    );

    let verify_out = bin().arg("verify").output().unwrap();
    assert!(!verify_out.status.success());
    assert!(
        !absent_store.exists(),
        "`loom verify` must not create an absent store"
    );

    // 2. `recover --dry-run --ack-manual <uuid>` must be rejected without touching State 4 journal,
    //    and `recover --dry-run` must report ALL journals in future tense even when an earlier
    //    journal is State 4 (Ambiguous).
    let store = tmp.path().join("rec-store");
    let paths = StorePaths::from_root(store.clone());

    let ws_amb = tmp.path().join("ws-amb");
    create_sample_workspace(&ws_amb, 401);
    let _ = sync_directory(
        &paths,
        &ws_amb,
        SyncOptions {
            name: Some("amb-pin".into()),
            force_two_rename: true,
            crash_at: Some(CrashPoint::AfterOrigToBackup),
            ..Default::default()
        },
    )
    .unwrap_err();
    // Create an unrelated directory at target so this journal enters State 4 (Ambiguous).
    fs::create_dir(&ws_amb).unwrap();
    let amb_j = read_journal_file(&list_journal_files(&paths.journal_dir).unwrap()[0]).unwrap();

    // Add a second journal in State 2 (Backup intact, original missing) by crafting a second sync
    // after moving the first journal aside briefly, then putting both back.
    let amb_j_path = paths
        .journal_dir
        .join(format!("{}.loom-journal", amb_j.op_uuid));
    let amb_j_saved = tmp.path().join("saved-amb.loom-journal");
    fs::rename(&amb_j_path, &amb_j_saved).unwrap();

    let ws_s2 = tmp.path().join("ws-s2");
    create_sample_workspace(&ws_s2, 402);
    let _ = sync_directory(
        &paths,
        &ws_s2,
        SyncOptions {
            force_two_rename: true,
            crash_at: Some(CrashPoint::AfterOrigToBackup),
            ..Default::default()
        },
    )
    .unwrap_err();
    let s2_j = read_journal_file(&list_journal_files(&paths.journal_dir).unwrap()[0]).unwrap();
    fs::rename(&amb_j_saved, &amb_j_path).unwrap();

    let rec_bin = || {
        let mut cmd = assert_cmd::cargo::cargo_bin_cmd!("loom");
        cmd.arg("--store").arg(&store);
        cmd
    };

    // Passing both `--dry-run` and `--ack-manual` must fail at CLI parsing and preserve journal!
    let conflict = rec_bin()
        .args(["recover", "--dry-run", "--ack-manual", &amb_j.op_uuid])
        .output()
        .unwrap();
    assert!(!conflict.status.success());
    assert!(
        amb_j_path.exists(),
        "`recover --dry-run --ack-manual` must never delete the journal"
    );

    // `recover --dry-run` must list BOTH journals in future tense and exit non-zero for State 4.
    let preview = rec_bin().args(["recover", "--dry-run"]).output().unwrap();
    assert!(!preview.status.success());
    let preview_out = String::from_utf8_lossy(&preview.stdout);
    assert!(
        preview_out.contains(&amb_j.op_uuid) && preview_out.contains("would keep all directories untouched"),
        "missing State 4 future-tense line in: {preview_out}"
    );
    assert!(
        preview_out.contains(&s2_j.op_uuid) && preview_out.contains("would restore backup"),
        "missing State 2 future-tense line (hidden by early return?) in: {preview_out}"
    );

    // 3. Corrupt journal + corrupt lockfile are surfaced truthfully in `store_status` AND emit
    //    typed `LoomWarning` events to a scoped warning sink.
    let corrupt_j = paths
        .journal_dir
        .join("01960000-0000-7000-8000-000000000bad.loom-journal");
    fs::write(&corrupt_j, b"not-a-valid-journal").unwrap();

    let proj = tmp.path().join("proj-corrupt-lock");
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("a.bin"), b"hello").unwrap();
    fs::write(
        proj.join("loom.toml"),
        "schema = 1\n[artifacts.a]\nsource = { path = \"a.bin\" }\ntransforms = [{ op = \"raw\", filename = \"a.bin\" }]\n",
    )
    .unwrap();
    // Temporarily move journals aside so `loom lock` can write the lockfile root cleanly.
    let saved_dir = tmp.path().join("saved-journals");
    fs::rename(&paths.journal_dir, &saved_dir).unwrap();
    fs::create_dir(&paths.journal_dir).unwrap();
    loom::retention::lock_manifest(
        &paths,
        loom::retention::LockOptions {
            manifest_path: Some(proj.join("loom.toml")),
            ..Default::default()
        },
    )
    .unwrap();
    fs::remove_dir(&paths.journal_dir).unwrap();
    fs::rename(&saved_dir, &paths.journal_dir).unwrap();

    // Corrupt `loom.lock` on disk!
    fs::write(proj.join("loom.lock"), b"<<<not valid toml>>>").unwrap();

    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured);
    let st = loom::diag::with_warning_sink(
        Arc::new(move |w| captured_clone.lock().unwrap().push(w.clone())),
        || loom::retention::store_status(&paths),
    )
    .unwrap();

    assert!(st.store_initialized);
    assert_eq!(st.unreadable_journals.len(), 1);
    assert!(st.tier2_workspaces.iter().any(|w| matches!(
        w.state,
        loom::retention::WorkspaceLockState::Unreadable { .. }
    )));
    let warnings = captured.lock().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| matches!(w, loom::diag::LoomWarning::CorruptLockfile { .. })),
        "expected typed CorruptLockfile warning, got {warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|w| matches!(w, loom::diag::LoomWarning::UnreadableJournal { .. })),
        "expected typed UnreadableJournal warning, got {warnings:?}"
    );
}

#[test]
fn refs_cow_block_cloning_isolation_when_env_set() {
    let Ok(base) = std::env::var("LOOM_REFS_TEST_DIR") else {
        // Opt-in test executed on a mounted Windows ReFS volume (e.g. Dev Drive or CI VHDX).
        return;
    };
    let root = std::path::PathBuf::from(base);
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    let paths = StorePaths::from_root(root.join("store"));
    let src = root.join("src");
    fs::create_dir_all(&src).unwrap();

    // Cluster-aligned single-chunk files (4 KiB and 64 KiB <= 128 KiB single-chunk threshold)
    // so ReFS `FSCTL_DUPLICATE_EXTENTS_TO_FILE` clones physical extents directly.
    let small_orig = vec![0x41u8; 4 * 1024];
    let medium_orig = vec![0x42u8; 64 * 1024];
    fs::write(src.join("small.bin"), &small_orig).unwrap();
    fs::write(src.join("medium.bin"), &medium_orig).unwrap();

    ingest_directory(&paths, &src, Some("refs-base")).unwrap();

    let out_a = root.join("attempt-a");
    let out_b = root.join("attempt-b");
    let rep_a = checkout(&paths, "pin:refs-base", &out_a, CheckoutOptions::default()).unwrap();
    let rep_b = checkout(&paths, "pin:refs-base", &out_b, CheckoutOptions::default()).unwrap();

    eprintln!(
        "[ReFS probe] attempt-a: cloned={} ({} B), copied={} ({} B); attempt-b: cloned={} ({} B)",
        rep_a.cloned_files,
        rep_a.cloned_bytes,
        rep_a.copied_files,
        rep_a.copied_bytes,
        rep_b.cloned_files,
        rep_b.cloned_bytes
    );

    assert_eq!(
        rep_a.cloned_files, 2,
        "expected both single-chunk files to CoW-clone on ReFS (got copied={})",
        rep_a.copied_files
    );
    assert_eq!(rep_a.copied_files, 0);
    assert_eq!(rep_b.cloned_files, 2);
    assert_eq!(rep_b.copied_files, 0);

    // Mutate attempt-a in place and prove attempt-b AND the store remain completely intact!
    let mut mutated = medium_orig.clone();
    mutated[0] = 0xFF;
    mutated[65535] = 0xEE;
    fs::write(out_a.join("medium.bin"), &mutated).unwrap();
    assert_eq!(fs::read(out_b.join("medium.bin")).unwrap(), medium_orig);
    verify_store(&paths).unwrap();

    // Exercise in-place `loom sync` on ReFS as well (FileIdInfo + MoveFileExW + ReFS clone).
    let sync_rep = sync_directory(
        &paths,
        &out_a,
        SyncOptions {
            name: Some("refs-synced".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(sync_rep.checkout.cloned_files, 2);
    assert_eq!(sync_rep.checkout.copied_files, 0);
    assert_eq!(fs::read(out_a.join("medium.bin")).unwrap(), mutated);
    verify_store(&paths).unwrap();

    let _ = fs::remove_dir_all(&root);
}
