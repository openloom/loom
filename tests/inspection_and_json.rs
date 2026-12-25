use std::fs;
use std::path::Path;
use std::time::Instant;

use loom::blob::BlobStore;
use loom::catalog::{
    Catalog, CatalogReadMode, SCHEMA_USER_VERSION, StoreOpenState, StorePaths, open_store_readonly,
};
use loom::diag::WarningCollector;
use loom::inspect::{
    ObservationStatus, StatusOptions, StatusScope, inspect_gc, inspect_recover, inspect_status,
    inspect_unpin, inspect_verify,
};
use loom::ops::ingest_directory;
use loom::recipe::discover_workspace;
use loom::retention::{LockOptions, lock_manifest};
use loom::sync::{CrashPoint, SyncOptions, sync_directory};
use loom::wire::{ChunkDigest, ChunkEntry, ChunkMap, KIND_CHUNK_MAP, KIND_TREE, Tree, TreeEntry, TreeEntryKind};
use rusqlite::params;
use serde_json::Value;

fn loom_cmd(store: &Path) -> assert_cmd::Command {
    let mut cmd = assert_cmd::cargo::cargo_bin_cmd!("loom");
    cmd.arg("--store").arg(store);
    cmd
}

fn parse_json_stdout(output: &std::process::Output) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.is_empty(),
        "expected empty stderr in --json mode, got:\n{stderr}\nstdout:\n{stdout}"
    );
    serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("stdout was not valid single JSON object: {e}\nstdout:\n{stdout}")
    })
}

fn write_local_recipe(project_dir: &Path, name: &str, payload_rel: &str, payload: &[u8]) {
    let payload_path = project_dir.join(payload_rel);
    fs::create_dir_all(payload_path.parent().unwrap()).unwrap();
    fs::write(&payload_path, payload).unwrap();
    let toml = format!(
        r#"schema = 1

[artifacts.{name}]
platforms = ["macos", "linux", "windows"]
source = {{ path = "{payload_rel}" }}
transforms = [{{ op = "raw", filename = "tool.bin" }}]
"#
    );
    fs::write(project_dir.join("loom.toml"), toml).unwrap();
}

#[test]
fn e1_e2_store_open_states_non_creating_and_exit_codes() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. Absent store: non-creating, exit 0 for status/gc/recover, exit 1 for verify.
    let absent = tmp.path().join("absent-store");
    let absent_paths = StorePaths::from_root(absent.clone());
    assert!(matches!(
        open_store_readonly(&absent_paths).unwrap(),
        StoreOpenState::Absent
    ));
    assert!(!absent.exists());

    let out = loom_cmd(&absent)
        .current_dir(tmp.path())
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v = parse_json_stdout(&out);
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["ok"], true);
    assert_eq!(v["command"], "status");
    assert_eq!(v["data"]["scope"], "store_summary");
    assert_eq!(v["data"]["store"]["state"], "absent");
    assert!(!absent.exists());

    // Alias `cache` normalizes `command` to `"status"`.
    let out = loom_cmd(&absent)
        .current_dir(tmp.path())
        .args(["--json", "cache"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v = parse_json_stdout(&out);
    assert_eq!(v["command"], "status");

    // `gc --dry-run --json` on absent store -> exit 0, dry_run = true.
    let out = loom_cmd(&absent)
        .args(["gc", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v = parse_json_stdout(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["dry_run"], true);
    assert_eq!(v["data"]["store"]["state"], "absent");
    assert!(!absent.exists());

    // `recover --dry-run --json` on absent store -> exit 0, empty journals.
    let out = loom_cmd(&absent)
        .args(["recover", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v = parse_json_stdout(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["journals"].as_array().unwrap().len(), 0);
    assert!(!absent.exists());

    // `verify --json` on absent store -> exit 1 (`loom::store::not_found`).
    let out = loom_cmd(&absent).args(["verify", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let v = parse_json_stdout(&out);
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "loom::store::not_found");
    assert!(!absent.exists());

    // 2. IncompleteMissingCatalog: chunks/ exists without catalog.sqlite -> exit 1.
    let missing_cat = tmp.path().join("missing-catalog");
    fs::create_dir_all(missing_cat.join("chunks")).unwrap();
    assert!(matches!(
        open_store_readonly(&StorePaths::from_root(missing_cat.clone())).unwrap(),
        StoreOpenState::IncompleteMissingCatalog { .. }
    ));
    let out = loom_cmd(&missing_cat)
        .current_dir(tmp.path())
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let v = parse_json_stdout(&out);
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "loom::store::incomplete");
    assert_eq!(v["error"]["store_state"], "incomplete");

    // 3. UninitializedSchema (user_version = 0) -> exit 1.
    let uninit = tmp.path().join("uninit-schema");
    fs::create_dir_all(&uninit).unwrap();
    {
        let conn = rusqlite::Connection::open(uninit.join("catalog.sqlite")).unwrap();
        conn.execute_batch("CREATE TABLE dummy(x INT);").unwrap();
    }
    assert!(matches!(
        open_store_readonly(&StorePaths::from_root(uninit.clone())).unwrap(),
        StoreOpenState::UninitializedSchema
    ));
    let out = loom_cmd(&uninit)
        .current_dir(tmp.path())
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let v = parse_json_stdout(&out);
    assert_eq!(v["error"]["code"], "loom::store::incomplete");

    // 4. NewerSchemaVersion (user_version = 99) -> exit 2 (`compatibility`).
    let newer = tmp.path().join("newer-schema");
    let newer_paths = StorePaths::from_root(newer.clone());
    newer_paths.ensure_layout().unwrap();
    {
        let _cat = Catalog::open_writable(&newer_paths.catalog_path).unwrap();
        let conn = rusqlite::Connection::open(&newer_paths.catalog_path).unwrap();
        conn.execute_batch("PRAGMA user_version = 99;").unwrap();
    }
    assert!(matches!(
        open_store_readonly(&newer_paths).unwrap(),
        StoreOpenState::NewerSchemaVersion { found: 99, .. }
    ));
    let out = loom_cmd(&newer)
        .current_dir(tmp.path())
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let v = parse_json_stdout(&out);
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "loom::store::schema_too_new");
    assert_eq!(v["error"]["category"], "compatibility");
    assert_eq!(v["error"]["store_state"], "incompatible");

    // 5. Unsupported mutator under `--json` -> exit 2 (`loom::cli::json_unsupported`).
    let out = loom_cmd(&absent)
        .args(["ingest", "--json", tmp.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let v = parse_json_stdout(&out);
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "loom::cli::json_unsupported");
    assert_eq!(v["error"]["category"], "policy_refusal");
}

#[test]
fn e3_upward_discovery_git_boundary_and_visibility_parity() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let paths = StorePaths::from_root(store.clone());

    // Create two completely separate projects + a separate Tier 1 pin.
    let proj_a = tmp.path().join("repo-a");
    let proj_b = tmp.path().join("secret-client-b");
    let unrelated_repo = proj_a.join("nested-unrelated-repo");
    let subdir_a = proj_a.join("crates").join("codegen");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(proj_a.join(".git")).unwrap();
    fs::create_dir_all(&subdir_a).unwrap();
    fs::create_dir_all(unrelated_repo.join(".git")).unwrap();
    fs::create_dir_all(&proj_b).unwrap();
    fs::create_dir_all(&outside).unwrap();

    write_local_recipe(&proj_a, "sdk", "assets/sdk.bin", b"sdk-payload-a");
    write_local_recipe(&proj_b, "secret_sdk", "assets/secret.bin", b"secret-payload-b");

    // Also ingest a separate Tier 1 pin whose name must stay hidden without `--all`.
    let pin_src = tmp.path().join("pin-src");
    fs::create_dir_all(&pin_src).unwrap();
    fs::write(pin_src.join("file.txt"), b"private-pin-bytes").unwrap();
    ingest_directory(&paths, &pin_src, Some("top-secret-pin")).unwrap();

    // Lock both projects.
    lock_manifest(
        &paths,
        LockOptions {
            manifest_path: Some(proj_a.join("loom.toml")),
            ..Default::default()
        },
    )
    .unwrap();
    lock_manifest(
        &paths,
        LockOptions {
            manifest_path: Some(proj_b.join("loom.toml")),
            ..Default::default()
        },
    )
    .unwrap();

    // Corrupt proj_b's lockfile so global mode emits a warning, while proj_a workspace mode MUST NOT read it!
    fs::write(proj_b.join("loom.lock"), "schema = 999\n").unwrap();

    // Upward discovery from `repo-a/crates/codegen` finds `repo-a/loom.toml`.
    let found = discover_workspace(None, &subdir_a).unwrap().unwrap();
    assert_eq!(
        found.manifest_path.unwrap(),
        fs::canonicalize(&proj_a).unwrap().join("loom.toml")
    );

    // Upward discovery from `repo-a/nested-unrelated-repo` stops at its own `.git` boundary!
    assert!(discover_workspace(None, &unrelated_repo).unwrap().is_none());

    // Workspace-scoped `loom status` from subdir (both human and `--json`) hides `secret-client-b` and `top-secret-pin`
    // and never reads `secret-client-b/loom.lock` (so warnings == []).
    let human_ws = loom_cmd(&store)
        .current_dir(&subdir_a)
        .arg("status")
        .output()
        .unwrap();
    assert_eq!(human_ws.status.code(), Some(0));
    let human_ws_out = String::from_utf8_lossy(&human_ws.stdout);
    assert!(human_ws_out.contains("sdk"));
    assert!(!human_ws_out.contains("secret-client-b"));
    assert!(!human_ws_out.contains("top-secret-pin"));

    let json_ws = loom_cmd(&store)
        .current_dir(&subdir_a)
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert_eq!(json_ws.status.code(), Some(0));
    let v = parse_json_stdout(&json_ws);
    assert_eq!(v["data"]["scope"], "workspace");
    assert_eq!(v["data"]["global"], Value::Null);
    assert_eq!(v["warnings"].as_array().unwrap().len(), 0);
    assert_eq!(v["data"]["workspace"]["artifacts"][0]["name"], "sdk");
    assert_eq!(
        v["data"]["workspace"]["artifacts"][0]["cached"]["value"],
        true
    );
    assert_eq!(
        v["data"]["workspace"]["artifacts"][0]["cached"]["source"],
        "catalog_index"
    );

    // Outside any workspace (`outside` dir): strict parity -> `store_summary` in both human and `--json`.
    let human_out = loom_cmd(&store)
        .current_dir(&outside)
        .arg("status")
        .output()
        .unwrap();
    assert_eq!(human_out.status.code(), Some(0));
    let human_out_str = String::from_utf8_lossy(&human_out.stdout);
    assert!(human_out_str.contains("loom status --all"));
    assert!(!human_out_str.contains("secret-client-b"));
    assert!(!human_out_str.contains("top-secret-pin"));

    let json_out = loom_cmd(&store)
        .current_dir(&outside)
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert_eq!(json_out.status.code(), Some(0));
    let v = parse_json_stdout(&json_out);
    assert_eq!(v["data"]["scope"], "store_summary");
    assert_eq!(v["data"]["summary"]["disk_chunk_bytes"]["status"], "skipped");
    assert_eq!(v["data"]["global"], Value::Null);
    assert!(!v.to_string().contains("secret-client-b"));
    assert!(!v.to_string().contains("top-secret-pin"));

    // Global `--all` reveals pins, workspaces, and surfaces the corrupt lockfile warning honestly.
    let json_all = loom_cmd(&store)
        .current_dir(&subdir_a)
        .args(["status", "--all", "--json"])
        .output()
        .unwrap();
    assert_eq!(json_all.status.code(), Some(0));
    let v = parse_json_stdout(&json_all);
    assert_eq!(v["data"]["scope"], "global");
    assert_eq!(
        v["data"]["global"]["storage"]["catalog_chunk_bytes"]["status"],
        "observed"
    );
    assert_eq!(
        v["data"]["global"]["storage"]["disk_chunk_bytes"]["status"],
        "skipped"
    );
    let warnings = v["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0]["code"], "loom::warning::corrupt_lockfile");

    // Opt-in `--reconcile-disk` observes `disk_chunk_bytes` from `disk_walk`.
    let json_reconcile = loom_cmd(&store)
        .current_dir(&subdir_a)
        .args(["status", "--all", "--reconcile-disk", "--json"])
        .output()
        .unwrap();
    assert_eq!(json_reconcile.status.code(), Some(0));
    let v = parse_json_stdout(&json_reconcile);
    assert_eq!(
        v["data"]["global"]["storage"]["disk_chunk_bytes"]["status"],
        "observed"
    );
    assert_eq!(
        v["data"]["global"]["storage"]["disk_chunk_bytes"]["source"],
        "disk_walk"
    );
}

#[test]
fn e4_json_envelope_and_exit_codes_for_verify_gc_unpin_frozen_and_state4_recover() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let paths = StorePaths::from_root(store.clone());

    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"hello-loom-rfc0005").unwrap();
    let ing = ingest_directory(&paths, &src, Some("demo-pin")).unwrap();

    // `verify --json` -> exit 0 with tree_edges & map_chunks counts.
    let out = loom_cmd(&store).args(["verify", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v = parse_json_stdout(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(v["command"], "verify");
    assert!(v["data"]["objects_checked"].as_u64().unwrap() >= 2);
    assert!(v["data"]["tree_edges_checked"].as_u64().unwrap() >= 1);
    assert!(v["data"]["map_chunks_checked"].as_u64().unwrap() >= 1);

    // `unpin --dry-run --json` -> exit 0, dry_run = true, pin still exists.
    let out = loom_cmd(&store)
        .args(["unpin", "demo-pin", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v = parse_json_stdout(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(v["command"], "unpin");
    assert_eq!(v["data"]["dry_run"], true);
    assert_eq!(v["data"]["pins_affected"], 1);
    assert_eq!(v["data"]["snapshot_id"], ing.snapshot_id.to_string());

    // `unpin --json` (apply) -> exit 0, dry_run = false.
    let out = loom_cmd(&store)
        .args(["unpin", "demo-pin", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v = parse_json_stdout(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["dry_run"], false);
    assert_eq!(v["data"]["pins_affected"], 1);

    // `gc --prune-cache --json` (apply) -> exit 0, dry_run = false, removes snapshot.
    let out = loom_cmd(&store)
        .args(["gc", "--prune-cache", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v = parse_json_stdout(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["dry_run"], false);
    assert_eq!(v["data"]["snapshots_removed"], 1);

    // Policy refusal (`--frozen` lockfile drift) -> exit 2.
    let proj = tmp.path().join("frozen-proj");
    fs::create_dir_all(&proj).unwrap();
    write_local_recipe(&proj, "tool", "assets/t.bin", b"v1");
    let out = loom_cmd(&store)
        .current_dir(&proj)
        .args(["fetch", "--frozen"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));

    // State 4 ambiguous recovery -> exit 3 with BOTH populated `data.journals` AND `error`!
    let ws = tmp.path().join("sync-ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("f.txt"), b"sync-data").unwrap();
    let _ = sync_directory(
        &paths,
        &ws,
        SyncOptions {
            crash_at: Some(CrashPoint::AfterFinalizeBeforeBackupDelete),
            force_two_rename: true,
            ..Default::default()
        },
    );
    // Tamper with the target directory so State 3b detects unexpected slot identities -> State 4!
    let moved_aside = tmp.path().join("moved-aside");
    fs::rename(&ws, &moved_aside).unwrap();
    fs::create_dir_all(&ws).unwrap();

    let out = loom_cmd(&store)
        .args(["recover", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    let v = parse_json_stdout(&out);
    assert_eq!(v["ok"], false);
    assert_eq!(v["command"], "recover");
    assert_eq!(v["data"]["dry_run"], true);
    assert_eq!(v["data"]["journals"][0]["state"], "ambiguous");
    assert_eq!(v["error"]["code"], "loom::sync::ambiguous_recovery");
    assert_eq!(v["error"]["category"], "ambiguous_recovery");
}

#[test]
fn e5_synthetic_scale_500_snapshots_200k_chunks_tier_a_latency() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("scale-store");
    let paths = StorePaths::from_root(store.clone());
    paths.ensure_layout().unwrap();

    let mut cat = Catalog::open_writable(&paths.catalog_path).unwrap();
    let mut target_tree_digest = None;

    // Populate 500 snapshots × 400 chunks each = 200,000 map_chunks rows in one transaction.
    {
        let tx = cat.conn_mut().transaction().unwrap();
        let mut insert_obj = tx
            .prepare("INSERT OR IGNORE INTO objects(kind, digest, bytes) VALUES (?1, ?2, ?3)")
            .unwrap();
        let mut insert_snap = tx
            .prepare(
                "INSERT INTO snapshots(snapshot_id, root_tree_kind, root_tree_digest, origin, created_at, logical_bytes)
                 VALUES (?1, 1, ?2, 'remote_recipe', ?3, ?4)",
            )
            .unwrap();
        let mut insert_smap = tx
            .prepare(
                "INSERT INTO snapshot_maps(snapshot_id, file_digest, map_kind, map_digest)
                 VALUES (?1, ?2, 2, ?3)",
            )
            .unwrap();
        let mut insert_mchunk = tx
            .prepare(
                "INSERT INTO map_chunks(map_kind, map_digest, seq, chunk_digest, length)
                 VALUES (2, ?1, ?2, ?3, ?4)",
            )
            .unwrap();

        let empty_tree = Tree { entries: Vec::new() };
        let empty_tree_bytes = empty_tree.encode().unwrap();

        for s in 0u32..500 {
            let sid = format!("snap_{s:026}");
            let mut root_dig = [0u8; 32];
            root_dig[0..4].copy_from_slice(&s.to_le_bytes());
            root_dig[31] = 1;
            let mut map_dig = [0u8; 32];
            map_dig[0..4].copy_from_slice(&s.to_le_bytes());
            map_dig[31] = 2;
            let mut file_dig = [0u8; 32];
            file_dig[0..4].copy_from_slice(&s.to_le_bytes());
            file_dig[31] = 3;

            insert_obj
                .execute(params![KIND_TREE, root_dig.as_slice(), empty_tree_bytes.as_slice()])
                .unwrap();
            let cm = ChunkMap {
                profile_id: 1,
                file_digest: loom::wire::FileDigest(file_dig),
                size: 400 * 1024,
                chunks: vec![ChunkEntry {
                    length: 400 * 1024,
                    chunk_digest: ChunkDigest(file_dig),
                }],
            };
            let cm_bytes = cm.encode().unwrap();
            insert_obj
                .execute(params![KIND_CHUNK_MAP, map_dig.as_slice(), cm_bytes.as_slice()])
                .unwrap();
            insert_snap
                .execute(params![sid, root_dig.as_slice(), 1_700_000_000i64 + s as i64, 400 * 1024i64])
                .unwrap();
            insert_smap
                .execute(params![sid, file_dig.as_slice(), map_dig.as_slice()])
                .unwrap();

            for c in 0u32..400 {
                let mut cd = [0u8; 32];
                cd[0..4].copy_from_slice(&s.to_le_bytes());
                cd[4..8].copy_from_slice(&c.to_le_bytes());
                insert_mchunk
                    .execute(params![map_dig.as_slice(), c as i64, cd.as_slice(), 1024i64])
                    .unwrap();
            }

            if s == 499 {
                target_tree_digest = Some(loom::wire::TreeDigest(root_dig));
            }
        }
        drop(insert_obj);
        drop(insert_snap);
        drop(insert_smap);
        drop(insert_mchunk);
        tx.commit().unwrap();
    }
    drop(cat);

    // Build a workspace with `loom.lock` referencing snapshot #499.
    let ws = tmp.path().join("scale-ws");
    fs::create_dir_all(&ws).unwrap();
    let td = target_tree_digest.unwrap().to_canonical();
    let lock = loom::recipe::LoomLock {
        schema: loom::recipe::RECIPE_SCHEMA_V1,
        artifacts: vec![loom::recipe::LockedArtifact {
            name: "big-sdk".to_owned(),
            recipe_digest: "blake3:0000000000000000000000000000000000000000000000000000000000000000"
                .to_owned(),
            platforms: loom::recipe::TargetPlatform::all_default(),
            source: loom::recipe::LockedSource::Path {
                path: "sdk.bin".to_owned(),
                size: 409600,
                blake3: "blake3:0000000000000000000000000000000000000000000000000000000000000000"
                    .to_owned(),
                sha256: "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                    .to_owned(),
            },
            pipeline: loom::recipe::LockedPipeline {
                adapter_version: 1,
                steps: vec![loom::recipe::LockedStep {
                    op: "raw".to_owned(),
                    version: 1,
                    filename: Some("sdk.bin".to_owned()),
                    executable: None,
                    prefix: None,
                    path: None,
                }],
            },
            output: loom::recipe::LockedOutput {
                wire_version: 1,
                tree_digest: td,
            },
            portability: loom::recipe::PortabilityFacts::default(),
        }],
    };
    fs::write(ws.join("loom.lock"), toml::to_string_pretty(&lock).unwrap()).unwrap();

    // Measure Tier A workspace `inspect_status` latency!
    let t0 = Instant::now();
    let warnings = WarningCollector::new();
    let outcome = inspect_status(
        &paths,
        &StatusOptions {
            all: false,
            manifest_path: None,
            start_dir: Some(ws.clone()),
            reconcile_disk: false,
            ..Default::default()
        },
        &warnings,
    )
    .unwrap();
    let tier_a_ms = t0.elapsed().as_millis();

    assert_eq!(outcome.data.scope, StatusScope::Workspace);
    assert_eq!(outcome.data.store.schema_version, Some(SCHEMA_USER_VERSION));
    assert_eq!(outcome.data.store.open_mode, Some(CatalogReadMode::LiveWal));
    let art = &outcome.data.workspace.unwrap().artifacts[0];
    assert_eq!(art.cached.status, ObservationStatus::Observed);
    assert_eq!(art.cached.value, Some(true));
    assert_eq!(art.distinct_chunk_bytes, Some(400 * 1024));

    // Measure Tier B global `inspect_status --all` latency (no disk walk).
    let t1 = Instant::now();
    let warnings_b = WarningCollector::new();
    let outcome_b = inspect_status(
        &paths,
        &StatusOptions {
            all: true,
            manifest_path: None,
            start_dir: Some(ws),
            reconcile_disk: false,
            ..Default::default()
        },
        &warnings_b,
    )
    .unwrap();
    let tier_b_ms = t1.elapsed().as_millis();
    assert_eq!(
        outcome_b.data.global.unwrap().storage.catalog_chunk_count,
        200_000
    );

    eprintln!("[RFC 0005 scale bench] 500 snaps / 200k chunks: Tier A = {tier_a_ms} ms, Tier B = {tier_b_ms} ms");
    assert!(
        tier_a_ms < 250,
        "Tier A workspace status took {tier_a_ms} ms (expected well under 100 ms in release / 250 ms in debug)"
    );

    // Silence unused imports when checking library APIs directly.
    let _ = (inspect_gc, inspect_recover, inspect_unpin, inspect_verify);
    let _ = TreeEntry {
        kind: TreeEntryKind::Symlink {
            target: "x".to_owned(),
        },
        name: "l".to_owned(),
    };
}

#[test]
fn per_0004_review_regressions_integrity_wal_incomplete_and_discovery() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. `verify --json` exits 2 with category "integrity" on corrupted chunk blob AND on index mismatch.
    let store = tmp.path().join("verify-store");
    let paths = StorePaths::from_root(store.clone());
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("data.txt"), b"integrity-check-bytes").unwrap();
    ingest_directory(&paths, &src, Some("p1")).unwrap();

    // Corrupt tree_edges index -> exit 2 (`loom::integrity::catalog_index`, category "integrity").
    {
        let conn = rusqlite::Connection::open(&paths.catalog_path).unwrap();
        conn.execute("DELETE FROM tree_edges", []).unwrap();
    }
    let out = loom_cmd(&store).args(["verify", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let v = parse_json_stdout(&out);
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "loom::integrity::catalog_index");
    assert_eq!(v["error"]["category"], "integrity");

    // Rebuild catalog, then corrupt an on-disk chunk blob -> exit 2 (`loom::integrity::digest_mismatch`).
    let lock = paths.acquire_exclusive().unwrap();
    loom::catalog::rebuild_catalog(&paths, &lock).unwrap();
    drop(lock);
    let mut corrupted = false;
    for shard in fs::read_dir(&paths.chunks_dir).unwrap() {
        let shard = shard.unwrap().path();
        if shard.is_dir() {
            for entry in fs::read_dir(&shard).unwrap() {
                let p = entry.unwrap().path();
                if p.is_file() {
                    let mut perms = fs::metadata(&p).unwrap().permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
                    perms.set_readonly(false);
                    fs::set_permissions(&p, perms).unwrap();
                    fs::write(&p, b"corrupted-chunk-bytes!").unwrap();
                    corrupted = true;
                    break;
                }
            }
        }
        if corrupted {
            break;
        }
    }
    assert!(corrupted);
    let out = loom_cmd(&store).args(["verify", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let v = parse_json_stdout(&out);
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "loom::integrity::digest_mismatch");
    assert_eq!(v["error"]["category"], "integrity");

    // 2. `gc` (non-dry-run) on an incomplete store (missing catalog.sqlite) refuses with exit 1
    //    and NEVER deletes chunks!
    let inc_store = tmp.path().join("inc-gc-store");
    let inc_paths = StorePaths::from_root(inc_store.clone());
    ingest_directory(&inc_paths, &src, Some("keep")).unwrap();
    fs::remove_file(&inc_paths.catalog_path).unwrap();
    let _ = fs::remove_file(inc_store.join("catalog.sqlite-wal"));
    let _ = fs::remove_file(inc_store.join("catalog.sqlite-shm"));
    let chunks_before = loom::blob::LooseBlobStore::open_readonly(
        inc_paths.chunks_dir.clone(),
        inc_paths.tmp_dir.clone(),
    )
    .list_all()
    .unwrap()
    .len();
    assert!(chunks_before > 0);

    let out = loom_cmd(&inc_store)
        .args(["gc", "--prune-cache", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let v = parse_json_stdout(&out);
    assert_eq!(v["error"]["code"], "loom::store::incomplete");
    let chunks_after = loom::blob::LooseBlobStore::open_readonly(
        inc_paths.chunks_dir.clone(),
        inc_paths.tmp_dir.clone(),
    )
    .list_all()
    .unwrap()
    .len();
    assert_eq!(chunks_before, chunks_after);

    // 3. `recover --dry-run --json` on an incomplete catalog STILL inspects `journal/` and emits
    //    `loom::warning::incomplete_catalog` (never `unreadable_journal`).
    let rec_store = tmp.path().join("rec-inc-store");
    let rec_paths = StorePaths::from_root(rec_store.clone());
    let ws_rec = tmp.path().join("ws-rec");
    fs::create_dir_all(&ws_rec).unwrap();
    fs::write(ws_rec.join("f.txt"), b"rec-bytes").unwrap();
    let _ = sync_directory(
        &rec_paths,
        &ws_rec,
        SyncOptions {
            crash_at: Some(CrashPoint::AfterJournalPreparing),
            ..Default::default()
        },
    );
    fs::remove_file(&rec_paths.catalog_path).unwrap();
    let _ = fs::remove_file(rec_store.join("catalog.sqlite-wal"));
    let _ = fs::remove_file(rec_store.join("catalog.sqlite-shm"));

    let out = loom_cmd(&rec_store)
        .args(["recover", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v = parse_json_stdout(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["store"]["state"], "incomplete");
    assert_eq!(v["data"]["journals"].as_array().unwrap().len(), 1);
    assert_eq!(v["data"]["journals"][0]["state"], "original_intact");
    assert_eq!(
        v["warnings"][0]["code"],
        "loom::warning::incomplete_catalog"
    );

    // 4. `unpin --json` (apply) captures `StartupRecoveryApplied` warnings in `warnings[]`.
    let unpin_store = tmp.path().join("unpin-warn-store");
    let unpin_paths = StorePaths::from_root(unpin_store.clone());
    ingest_directory(&unpin_paths, &src, Some("removable")).unwrap();
    let ws_u = tmp.path().join("ws-u");
    fs::create_dir_all(&ws_u).unwrap();
    fs::write(ws_u.join("u.txt"), b"u-bytes").unwrap();
    let _ = sync_directory(
        &unpin_paths,
        &ws_u,
        SyncOptions {
            crash_at: Some(CrashPoint::AfterJournalPreparing),
            ..Default::default()
        },
    );
    let out = loom_cmd(&unpin_store)
        .args(["unpin", "removable", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v = parse_json_stdout(&out);
    assert_eq!(v["ok"], true);
    assert!(
        v["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["code"] == "loom::warning::startup_recovery_applied")
    );

    // 5. `discover_workspace`: `.git` regular file (worktree boundary), relative `--manifest`
    //    with `start_dir != CWD`, directory rejection, and unreadable `loom.toml` + `loom.lock`
    //    human output parity.
    let parent_proj = tmp.path().join("parent-proj");
    let worktree_child = parent_proj.join("nested-worktree");
    fs::create_dir_all(&worktree_child).unwrap();
    write_local_recipe(&parent_proj, "a", "x.bin", b"1");
    fs::write(worktree_child.join(".git"), "gitdir: /somewhere/else\n").unwrap();
    assert!(
        discover_workspace(None, &worktree_child)
            .unwrap()
            .is_none(),
        "a `.git` regular file (git worktree) must stop upward traversal"
    );

    let rel_found = discover_workspace(Some(Path::new("../loom.toml")), &worktree_child)
        .unwrap()
        .unwrap();
    assert_eq!(
        rel_found.manifest_path.unwrap(),
        fs::canonicalize(&parent_proj).unwrap().join("loom.toml")
    );
    assert!(
        discover_workspace(Some(&parent_proj), &worktree_child).is_err(),
        "`--manifest` pointing to a directory must fail cleanly"
    );

    // Unreadable `loom.toml` AND unreadable `loom.lock` both appear in human output (parity with --json).
    let broken_ws = tmp.path().join("broken-ws");
    fs::create_dir_all(&broken_ws).unwrap();
    fs::write(broken_ws.join("loom.toml"), "not valid toml [[[").unwrap();
    fs::write(broken_ws.join("loom.lock"), "schema = 999\n").unwrap();
    let human_broken = loom_cmd(&unpin_store)
        .current_dir(&broken_ws)
        .arg("status")
        .output()
        .unwrap();
    assert_eq!(human_broken.status.code(), Some(0));
    let out_str = String::from_utf8_lossy(&human_broken.stdout);
    assert!(out_str.contains("Manifest:") && out_str.contains("[unreadable:"));
    assert!(out_str.contains("Lockfile:") && out_str.contains("unsupported lockfile schema"));

    // 6. Unix read-only store directory: `ImmutableNoWal` vs `ReadOnlyUncheckpointedWal` (exit 2).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let ro_store = tmp.path().join("ro-wal-store");
        let ro_paths = StorePaths::from_root(ro_store.clone());
        ingest_directory(&ro_paths, &src, Some("ro-pin")).unwrap();
        // Checkpoint and remove WAL so read-only dir uses `ImmutableNoWal`.
        {
            let conn = rusqlite::Connection::open(&ro_paths.catalog_path).unwrap();
            let _: (i32, i32, i32) = conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .unwrap();
        }
        let _ = fs::remove_file(ro_store.join("catalog.sqlite-wal"));
        let _ = fs::remove_file(ro_store.join("catalog.sqlite-shm"));
        fs::set_permissions(&ro_paths.catalog_path, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&ro_store, fs::Permissions::from_mode(0o555)).unwrap();

        let imm_out = loom_cmd(&ro_store)
            .current_dir(tmp.path())
            .args(["status", "--json"])
            .output()
            .unwrap();
        assert_eq!(imm_out.status.code(), Some(0));
        let v = parse_json_stdout(&imm_out);
        assert_eq!(v["data"]["store"]["state"], "ready");
        assert_eq!(v["data"]["store"]["open_mode"], "immutable_no_wal");

        // Restore write perms, plant a non-empty `-wal` file, lock dir read-only again -> exit 2!
        fs::set_permissions(&ro_store, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(ro_store.join("catalog.sqlite-wal"), vec![0u8; 4096]).unwrap();
        fs::set_permissions(
            ro_store.join("catalog.sqlite-wal"),
            fs::Permissions::from_mode(0o444),
        )
        .unwrap();
        fs::set_permissions(&ro_store, fs::Permissions::from_mode(0o555)).unwrap();

        let wal_out = loom_cmd(&ro_store)
            .current_dir(tmp.path())
            .args(["status", "--json"])
            .output()
            .unwrap();
        // Restore perms BEFORE asserting so tempdir cleanup always succeeds!
        fs::set_permissions(&ro_store, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&ro_paths.catalog_path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(
            ro_store.join("catalog.sqlite-wal"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();

        assert_eq!(wal_out.status.code(), Some(2));
        let v = parse_json_stdout(&wal_out);
        assert_eq!(v["ok"], false);
        assert_eq!(v["error"]["code"], "loom::store::readonly_wal");
        assert_eq!(v["error"]["category"], "compatibility");
        assert_eq!(v["error"]["store_state"], "incompatible");
    }
}
