use std::fs;
use std::path::Path;

use loom::catalog::StorePaths;
use loom::ops::{CheckoutOptions, checkout, ingest_directory_with_reason};
use loom::retention::{LockOptions, lock_manifest};
use loom::tree_inspect::DiffTarget;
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

fn pseudo_random_bytes(len: usize, seed: u64) -> Vec<u8> {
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

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

#[cfg(unix)]
fn make_symlink(target: &str, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}

#[test]
fn diff_target_syntactic_parser_never_touches_filesystem() {
    // Explicit path: prefix preserves remainder verbatim (including colons, bare names, Windows paths).
    assert!(matches!(
        DiffTarget::parse("path:build").unwrap(),
        DiffTarget::LivePath(p) if p.to_str() == Some("build")
    ));
    assert!(matches!(
        DiffTarget::parse("path:dir:v1").unwrap(),
        DiffTarget::LivePath(p) if p.to_str() == Some("dir:v1")
    ));
    assert!(matches!(
        DiffTarget::parse(r"path:C:\work\.tools\llvm").unwrap(),
        DiffTarget::LivePath(p) if p.to_str() == Some(r"C:\work\.tools\llvm")
    ));
    assert!(DiffTarget::parse("path:").is_err());

    // Unambiguous syntactic local paths (tab-completion friendly, zero Path::exists).
    for raw in [
        ".",
        "..",
        "./.tools/llvm",
        "../other",
        "/tmp/out",
        r".\tools\llvm",
        r"..\other",
        r"\abs\win",
        r"C:\work\sdk",
        "D:/work/sdk",
        ".tools/llvm",
        "build/out",
    ] {
        assert!(
            matches!(DiffTarget::parse(raw).unwrap(), DiffTarget::LivePath(_)),
            "expected `{raw}` to parse as LivePath"
        );
    }

    // Stored references (including subpaths with `/`, which appear AFTER `:`).
    for raw in [
        "llvm",
        "pin:llvm-18",
        "pin:llvm-18:bin/clang",
        "lock:llvm",
        "lock:llvm:lib/clang/19/include",
        "blake3:0123456789abcdef",
        "blake3:0123456789abcdef:bin/clang",
        "pin:path",
        "pin:path:sub/file",
    ] {
        assert!(
            matches!(DiffTarget::parse(raw).unwrap(), DiffTarget::Stored(_)),
            "expected `{raw}` to parse as Stored"
        );
    }
}

#[test]
fn inspect_ls_and_diff_zero_blob_merkle_folding_and_chunk_reuse() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let paths = StorePaths::from_root(store_dir.clone());

    // Build v1 directory with an unchanged subtree (`unchanged/`), a multi-chunk binary (`bin/tool`),
    // a regular file, an empty file, and (on Unix) a symlink + executable bit.
    let v1 = tmp.path().join("v1");
    fs::create_dir_all(v1.join("unchanged/deep")).unwrap();
    fs::create_dir_all(v1.join("bin")).unwrap();
    fs::create_dir_all(v1.join("docs")).unwrap();

    let shared_chunk_payload = pseudo_random_bytes(900 * 1024, 0x1111_2222);
    let tail_v1 = pseudo_random_bytes(700 * 1024, 0x3333_4444);
    let mut bin_v1 = shared_chunk_payload.clone();
    bin_v1.extend_from_slice(&tail_v1);

    let other_file_bytes = pseudo_random_bytes(600 * 1024, 0x5555_6666);

    fs::write(v1.join("unchanged/deep/keep.txt"), b"never changes").unwrap();
    fs::write(v1.join("unchanged/other.bin"), &other_file_bytes).unwrap();
    fs::write(v1.join("bin/tool"), &bin_v1).unwrap();
    fs::write(v1.join("bin/empty.txt"), b"").unwrap();
    fs::write(v1.join("docs/old.md"), b"old docs").unwrap();
    fs::write(v1.join("docs/mode.sh"), b"#!/bin/sh\necho hi\n").unwrap();
    #[cfg(unix)]
    {
        make_executable(&v1.join("bin/tool"));
        make_symlink("tool", &v1.join("bin/tool-link"));
    }

    // Build v2 directory sharing `unchanged/`, modifying `bin/tool` tail (preserving prefix chunks!),
    // adding a file that reuses `other_file_bytes` (cross-file chunk reuse), removing `docs/old.md`,
    // and flipping `docs/mode.sh` executable bit + symlink target on Unix.
    let v2 = tmp.path().join("v2");
    fs::create_dir_all(v2.join("unchanged/deep")).unwrap();
    fs::create_dir_all(v2.join("bin")).unwrap();
    fs::create_dir_all(v2.join("docs")).unwrap();

    let tail_v2 = pseudo_random_bytes(700 * 1024, 0x9999_AAAA);
    let mut bin_v2 = shared_chunk_payload.clone();
    bin_v2.extend_from_slice(&tail_v2);

    fs::write(v2.join("unchanged/deep/keep.txt"), b"never changes").unwrap();
    fs::write(v2.join("unchanged/other.bin"), &other_file_bytes).unwrap();
    fs::write(v2.join("bin/tool"), &bin_v2).unwrap();
    fs::write(v2.join("bin/empty.txt"), b"").unwrap();
    fs::write(v2.join("docs/new.bin"), &other_file_bytes).unwrap();
    fs::write(v2.join("docs/mode.sh"), b"#!/bin/sh\necho hi\n").unwrap();
    #[cfg(unix)]
    {
        make_executable(&v2.join("bin/tool"));
        make_executable(&v2.join("docs/mode.sh"));
        make_symlink("empty.txt", &v2.join("bin/tool-link"));
    }

    ingest_directory_with_reason(&paths, &v1, Some("sdk-v1"), Some("baseline release")).unwrap();
    ingest_directory_with_reason(&paths, &v2, Some("sdk-v2"), Some("next release")).unwrap();

    // ZERO-BLOB PROOF (E1): delete the entire `chunks/` directory on disk!
    // `inspect`, `ls`, and stored `diff --chunks` MUST still succeed with zero blob reads.
    fs::remove_dir_all(&paths.chunks_dir).unwrap();

    // 1. `loom inspect pin:sdk-v1 --json`
    let out = loom_cmd(&store_dir)
        .args(["inspect", "pin:sdk-v1", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v = parse_json_stdout(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(v["command"], "inspect");
    assert_eq!(v["data"]["cached"]["value"], true);
    assert_eq!(v["data"]["pins"][0]["name"], "sdk-v1");
    assert_eq!(v["data"]["pins"][0]["reason"], "baseline release");
    assert_eq!(v["data"]["counts"]["value"]["empty_files"], 1);
    assert!(v["data"]["distinct_chunk_bytes"]["value"].as_u64().unwrap() > 0);

    // 2. `loom inspect` file subpath & symlink subpath (Unix)
    let out = loom_cmd(&store_dir)
        .args(["inspect", "pin:sdk-v1:bin/tool", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let fv = parse_json_stdout(&out);
    assert_eq!(fv["data"]["target_kind"], "file");
    assert_eq!(fv["data"]["subpath"], "bin/tool");
    assert!(fv["data"]["file"]["chunk_count"].as_u64().unwrap() >= 2);
    assert_eq!(fv["data"]["file"]["profile_id"], 1);

    let out = loom_cmd(&store_dir)
        .args(["inspect", "pin:sdk-v1:bin/empty.txt", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let ev = parse_json_stdout(&out);
    assert_eq!(ev["data"]["file"]["chunk_count"], 0);
    assert!(ev["data"]["file"]["map_digest"].is_null());

    #[cfg(unix)]
    {
        let out = loom_cmd(&store_dir)
            .args(["inspect", "pin:sdk-v1:bin/tool-link", "--json"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0));
        let sv = parse_json_stdout(&out);
        assert_eq!(sv["data"]["target_kind"], "symlink");
        assert_eq!(sv["data"]["symlink"]["target"], "tool");
        assert_eq!(sv["data"]["symlink"]["resolved_in_tree"], "file");
    }

    // 3. `loom ls` canonical UTF-8 order, `--max-depth`, `--recursive`, and `--max-depth 0` error
    let out = loom_cmd(&store_dir)
        .args(["ls", "pin:sdk-v1", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let lsv = parse_json_stdout(&out);
    let root_names: Vec<&str> = lsv["data"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(root_names, vec!["bin", "docs", "unchanged"]);

    let out = loom_cmd(&store_dir)
        .args(["ls", "--max-depth", "2", "pin:sdk-v1", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let ls2 = parse_json_stdout(&out);
    let paths_d2: Vec<&str> = ls2["data"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert!(paths_d2.contains(&"unchanged/deep"));
    assert!(
        !paths_d2.contains(&"unchanged/deep/keep.txt"),
        "depth 2 must not descend into depth 3"
    );

    let out = loom_cmd(&store_dir)
        .args(["ls", "-R", "pin:sdk-v1", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let lsr = parse_json_stdout(&out);
    let paths_r: Vec<&str> = lsr["data"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert!(paths_r.contains(&"unchanged/deep/keep.txt"));

    let out = loom_cmd(&store_dir)
        .args(["ls", "--max-depth", "0", "pin:sdk-v1", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));

    // 4. `loom diff pin:sdk-v1 pin:sdk-v2 --chunks --json`:
    //    - Merkle folds `unchanged/` (`folded_subtrees >= 1`)
    //    - Exits 0 even when trees differ
    //    - Detects same-file and cross-file FastCDC chunk reuse strictly from catalog.sqlite!
    let out = loom_cmd(&store_dir)
        .args(["diff", "pin:sdk-v1", "pin:sdk-v2", "--chunks", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let dv = parse_json_stdout(&out);
    assert_eq!(dv["ok"], true);
    assert_eq!(dv["command"], "diff");
    assert_eq!(dv["data"]["identical"], false);
    assert!(
        dv["data"]["folded_subtrees"].as_u64().unwrap() >= 1,
        "unchanged/ subtree must be Merkle-folded"
    );
    assert_eq!(dv["data"]["summary"]["chunks"]["status"], "observed");
    assert_eq!(dv["data"]["summary"]["chunks"]["source"], "catalog_index");
    assert!(dv["data"]["summary"]["chunks"]["value"]["reused_chunk_bytes"].as_u64().unwrap() > 0);
    assert!(dv["data"]["summary"]["chunks"]["value"]["new_chunk_bytes"].as_u64().unwrap() > 0);

    let changes = dv["data"]["changes"].as_array().unwrap();
    let tool_change = changes
        .iter()
        .find(|c| c["path"] == "bin/tool")
        .expect("bin/tool modified");
    assert_eq!(tool_change["kind"], "modified_content");
    let tool_chunks = tool_change["chunk_delta"]["chunks"].as_array().unwrap();
    assert!(
        tool_chunks.iter().any(|c| c["reuse"] == "reused_same_file"),
        "prefix of bin/tool must reuse chunks from same file"
    );
    assert!(
        tool_chunks.iter().any(|c| c["reuse"] == "new"),
        "modified tail of bin/tool must introduce new chunks"
    );

    let added_copy = changes
        .iter()
        .find(|c| c["path"] == "docs/new.bin")
        .expect("docs/new.bin added");
    assert_eq!(added_copy["kind"], "added");
    assert!(
        added_copy["chunk_delta"]["chunks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["reuse"] == "reused_other_file"),
        "docs/new.bin matches unchanged/other.bin and must report reused_other_file"
    );

    assert!(
        changes
            .iter()
            .any(|c| c["path"] == "docs/old.md" && c["kind"] == "removed")
    );
    #[cfg(unix)]
    {
        assert!(
            changes
                .iter()
                .any(|c| c["path"] == "docs/mode.sh" && c["kind"] == "modified_executable")
        );
        assert!(
            changes
                .iter()
                .any(|c| c["path"] == "bin/tool-link" && c["kind"] == "modified_symlink")
        );
    }

    // Identical comparison folds root directly (`folded_subtrees == 1`, `identical == true`).
    let out = loom_cmd(&store_dir)
        .args(["diff", "pin:sdk-v1", "pin:sdk-v1", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let same = parse_json_stdout(&out);
    assert_eq!(same["data"]["identical"], true);
    assert_eq!(same["data"]["folded_subtrees"], 1);
}

#[test]
fn uncached_lock_artifact_inspect_succeeds_on_absent_store_and_ls_returns_not_cached() {
    let tmp = tempfile::tempdir().unwrap();
    let warm_store = tmp.path().join("warm-store");
    let absent_store = tmp.path().join("absent-store");
    let project = tmp.path().join("project");
    fs::create_dir_all(project.join("vendor")).unwrap();
    fs::write(project.join("vendor/tool.bin"), b"hello-tool-v1").unwrap();
    fs::write(
        project.join("loom.toml"),
        r#"schema = 1

[artifacts.tool]
platforms = ["linux", "macos", "windows"]
source = { path = "vendor/tool.bin" }
transforms = [{ op = "raw", filename = "tool.bin" }]
"#,
    )
    .unwrap();

    // Lock into warm_store so `loom.lock` exists in `project`.
    let warm_paths = StorePaths::from_root(warm_store);
    lock_manifest(
        &warm_paths,
        LockOptions {
            manifest_path: Some(project.join("loom.toml")),
            ..Default::default()
        },
    )
    .unwrap();

    // Inspect `lock:tool` against `absent_store`: succeeds (exit 0), reports `cached = false`,
    // preserves lockfile metadata, and NEVER creates `absent_store`.
    let out = loom_cmd(&absent_store)
        .current_dir(&project)
        .args(["inspect", "lock:tool", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(!absent_store.exists(), "inspect must never create an absent store");
    let v = parse_json_stdout(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["store"]["state"], "absent");
    assert_eq!(v["data"]["cached"]["value"], false);
    assert_eq!(v["data"]["workspace"]["artifact_name"], "tool");
    assert_eq!(v["data"]["workspace"]["drift_state"], "not_cached");
    assert_eq!(v["data"]["portability"]["source"], "lockfile");
    assert_eq!(v["data"]["counts"]["status"], "skipped");

    // `loom ls lock:tool` and subpath `loom inspect lock:tool:tool.bin` fail with `loom::store::not_cached` (exit 1).
    let out = loom_cmd(&absent_store)
        .current_dir(&project)
        .args(["ls", "lock:tool", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let lsv = parse_json_stdout(&out);
    assert_eq!(lsv["ok"], false);
    assert_eq!(lsv["error"]["code"], "loom::store::not_cached");
    assert!(!absent_store.exists());

    let out = loom_cmd(&absent_store)
        .current_dir(&project)
        .args(["inspect", "lock:tool:tool.bin", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let spv = parse_json_stdout(&out);
    assert_eq!(spv["error"]["code"], "loom::store::not_cached");
}

#[test]
fn live_diff_stored_vs_live_live_vs_live_and_non_canonical_reporting() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let absent_store = tmp.path().join("never-created-store");
    let paths = StorePaths::from_root(store_dir.clone());

    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    let big = pseudo_random_bytes(300 * 1024, 0xABCD);
    fs::write(src.join("sub/data.bin"), &big).unwrap();
    fs::write(src.join("hello.txt"), b"hello").unwrap();

    ingest_directory_with_reason(&paths, &src, Some("demo"), None).unwrap();

    let live = tmp.path().join("live-checkout");
    checkout(
        &paths,
        "pin:demo",
        &live,
        CheckoutOptions::default(),
    )
    .unwrap();

    // 1. Clean stored-vs-live match using syntactic relative path `./live-checkout`
    let out = loom_cmd(&store_dir)
        .current_dir(tmp.path())
        .args(["diff", "pin:demo", "./live-checkout", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v = parse_json_stdout(&out);
    assert_eq!(v["data"]["identical"], true);
    assert_eq!(v["data"]["content_identical"], true);
    assert_eq!(v["data"]["summary"]["chunks"]["status"], "skipped");

    // 2. Edit a file + add an untracked file + drop a non-canonical escaping symlink (on Unix):
    //    `loom diff` must NOT abort on the escaping symlink — it reports BOTH the edits and
    //    the `non_canonical` item in one pass, with `tree_digest.status == "not_tested"`!
    let mut big_mod = big.clone();
    if let Some(last) = big_mod.last_mut() {
        *last ^= 0xFF;
    }
    fs::write(live.join("sub/data.bin"), &big_mod).unwrap();
    fs::write(live.join("extra.txt"), b"untracked").unwrap();
    #[cfg(unix)]
    make_symlink("/etc/hosts", &live.join("bad-link"));

    let out = loom_cmd(&store_dir)
        .args([
            "diff",
            "pin:demo",
            &format!("path:{}", live.display()),
            "--chunks",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let dv = parse_json_stdout(&out);
    assert_eq!(dv["data"]["identical"], false);
    assert_eq!(dv["data"]["content_identical"], false);
    assert_eq!(dv["data"]["summary"]["chunks"]["status"], "observed");
    let changes = dv["data"]["changes"].as_array().unwrap();
    assert!(changes.iter().any(|c| c["path"] == "sub/data.bin" && c["kind"] == "modified_content"));
    assert!(changes.iter().any(|c| c["path"] == "extra.txt" && c["kind"] == "added"));

    #[cfg(unix)]
    {
        assert_eq!(dv["data"]["right"]["tree_digest"]["status"], "not_tested");
        assert_eq!(dv["data"]["summary"]["non_canonical"], 1);
        assert!(changes.iter().any(|c| {
            c["path"] == "bad-link"
                && c["kind"] == "non_canonical"
                && c["side"] == "right"
                && c["non_canonical_reason"] == "invalid_symlink_target"
        }));
    }

    // 3. Live-vs-live NEVER opens or creates `~/.loom/store`!
    let out = loom_cmd(&absent_store)
        .args([
            "diff",
            &format!("path:{}", src.display()),
            &format!("path:{}", live.display()),
            "--chunks",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(
        !absent_store.exists(),
        "live-vs-live diff must never create an absent store"
    );
    let lv = parse_json_stdout(&out);
    assert!(lv["data"]["store"].is_null());
    assert_eq!(lv["data"]["identical"], false);
    assert_eq!(lv["data"]["summary"]["chunks"]["status"], "observed");
}

#[test]
fn config_check_offline_diagnostics_frozen_and_schema_conformance() {
    let tmp = tempfile::tempdir().unwrap();
    let absent_store = tmp.path().join("absent-store");

    // 1. Multi-diagnostic invalid manifest reports multiple errors in a single pass (exit 1).
    let bad_proj = tmp.path().join("bad-proj");
    fs::create_dir_all(&bad_proj).unwrap();
    fs::write(
        bad_proj.join("loom.toml"),
        r#"schema = 1
unexpected_top = true

[artifacts.bad-url]
platforms = ["linux", "linux"]
source = { url = "http://insecure.example.org/a.tar.gz", sha256 = "not-a-sha" }
transforms = [{ op = "subpath", path = "a" }, { op = "untar" }]

[artifacts.bad-order]
source = { path = "../escapes/project.tar" }
transforms = [{ op = "gunzip" }, { op = "unzip" }]
"#,
    )
    .unwrap();

    let out = loom_cmd(&absent_store)
        .current_dir(&bad_proj)
        .args(["config", "check", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(!absent_store.exists(), "config check must never touch store");
    let v = parse_json_stdout(&out);
    assert_eq!(v["ok"], false);
    assert_eq!(v["command"], "config check");
    assert_eq!(v["data"]["manifest_valid"], false);
    let diags = v["data"]["diagnostics"].as_array().unwrap();
    assert!(
        diags.len() >= 6,
        "expected all errors collected in one pass, got {diags:#?}"
    );

    // 2. Valid manifest with missing local source emits warning; `--frozen` without lockfile exits 2.
    let good_proj = tmp.path().join("good-proj");
    fs::create_dir_all(&good_proj).unwrap();
    fs::write(
        good_proj.join("loom.toml"),
        r#"schema = 1

[artifacts.sdk]
platforms = ["linux", "macos", "windows"]
source = { path = "dist/sdk.bin" }
transforms = [{ op = "raw", filename = "sdk.bin" }]
"#,
    )
    .unwrap();

    let out = loom_cmd(&absent_store)
        .current_dir(&good_proj)
        .args(["config", "check", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let gv = parse_json_stdout(&out);
    assert_eq!(gv["ok"], true);
    assert_eq!(gv["data"]["manifest_valid"], true);
    assert_eq!(gv["data"]["artifacts"][0]["local_source_present"]["value"], false);
    assert_eq!(gv["warnings"][0]["code"], "loom::warning::missing_local_source");

    let out = loom_cmd(&absent_store)
        .current_dir(&good_proj)
        .args(["config", "check", "--frozen", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let fv = parse_json_stdout(&out);
    assert_eq!(fv["ok"], false);
    assert_eq!(fv["error"]["code"], "loom::lockfile::drift");

    // 3. Create the local source, lock it, verify `--frozen` passes (exit 0), then drift `loom.toml`
    //    and verify non-frozen exits 0 (reporting drift) while `--frozen` exits 2.
    fs::create_dir_all(good_proj.join("dist")).unwrap();
    fs::write(good_proj.join("dist/sdk.bin"), b"sdk-bytes").unwrap();
    let lock_store = tmp.path().join("lock-store");
    lock_manifest(
        &StorePaths::from_root(lock_store),
        LockOptions {
            manifest_path: Some(good_proj.join("loom.toml")),
            ..Default::default()
        },
    )
    .unwrap();

    let out = loom_cmd(&absent_store)
        .current_dir(&good_proj)
        .args(["config", "check", "--frozen", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let sv = parse_json_stdout(&out);
    assert_eq!(sv["data"]["lockfile"]["drift_summary"]["synced"], 1);
    assert_eq!(sv["data"]["artifacts"][0]["local_source_present"]["value"], true);

    // Drift loom.toml (mark executable = true)
    fs::write(
        good_proj.join("loom.toml"),
        r#"schema = 1

[artifacts.sdk]
platforms = ["linux", "macos", "windows"]
source = { path = "dist/sdk.bin" }
transforms = [{ op = "raw", filename = "sdk.bin", executable = true }]
"#,
    )
    .unwrap();

    let out = loom_cmd(&absent_store)
        .current_dir(&good_proj)
        .args(["config", "check", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let drift_v = parse_json_stdout(&out);
    assert_eq!(drift_v["data"]["lockfile"]["drift_summary"]["drifted"], 1);

    let out = loom_cmd(&absent_store)
        .current_dir(&good_proj)
        .args(["config", "check", "--frozen", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(!absent_store.exists());

    // 4. `loom config schema` raw output (Draft 2020-12) and `--json` envelope output.
    let out = loom_cmd(&absent_store)
        .args(["config", "schema"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let raw_schema: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        raw_schema["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert_eq!(raw_schema["additionalProperties"], false);
    assert_eq!(raw_schema["properties"]["schema"]["const"], 1);
    assert!(raw_schema["$defs"]["transform"]["oneOf"].is_array());

    let out = loom_cmd(&absent_store)
        .args(["--json", "config", "schema", "--target", "lock"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let env_schema = parse_json_stdout(&out);
    assert_eq!(env_schema["ok"], true);
    assert_eq!(env_schema["command"], "config schema");
    assert_eq!(env_schema["data"]["target"], "lock");
    assert_eq!(
        env_schema["data"]["json_schema"]["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert!(!absent_store.exists());
}

#[test]
fn live_diff_reversed_escaping_and_cyclic_symlinks_and_ambiguous_ref() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let paths = StorePaths::from_root(store_dir.clone());

    let dir_a = tmp.path().join("a");
    fs::create_dir_all(&dir_a).unwrap();
    fs::write(dir_a.join("file.txt"), b"alpha").unwrap();
    ingest_directory_with_reason(&paths, &dir_a, Some("shared"), None).unwrap();

    // Workspace with an artifact also named `shared` pointing to a DIFFERENT digest -> AmbiguousRef (exit 2).
    let proj = tmp.path().join("proj");
    fs::create_dir_all(proj.join("vendor")).unwrap();
    fs::write(proj.join("vendor/b.bin"), b"beta").unwrap();
    fs::write(
        proj.join("loom.toml"),
        r#"schema = 1

[artifacts.shared]
platforms = ["linux", "macos", "windows"]
source = { path = "vendor/b.bin" }
transforms = [{ op = "raw", filename = "b.bin" }]
"#,
    )
    .unwrap();
    lock_manifest(
        &paths,
        LockOptions {
            manifest_path: Some(proj.join("loom.toml")),
            ..Default::default()
        },
    )
    .unwrap();

    let out = loom_cmd(&store_dir)
        .current_dir(&proj)
        .args(["inspect", "shared", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let amb = parse_json_stdout(&out);
    assert_eq!(amb["error"]["code"], "loom::reference::ambiguous");

    // Reversed live-vs-stored diff (`path:<live>` on left, `pin:shared` on right) + escaping & cyclic symlinks on Unix.
    let live = tmp.path().join("live-rev");
    fs::create_dir_all(live.join("sub")).unwrap();
    fs::write(live.join("file.txt"), b"alpha-edited").unwrap();
    #[cfg(unix)]
    {
        make_symlink("../../outside", &live.join("sub/escape"));
        make_symlink("b", &live.join("sub/a"));
        make_symlink("a", &live.join("sub/b"));
    }

    let out = loom_cmd(&store_dir)
        .args([
            "diff",
            &format!("path:{}", live.display()),
            "pin:shared",
            "--chunks",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let dv = parse_json_stdout(&out);
    assert_eq!(dv["data"]["identical"], false);
    assert_eq!(dv["data"]["summary"]["chunks"]["status"], "observed");
    let changes = dv["data"]["changes"].as_array().unwrap();
    assert!(changes.iter().any(|c| c["path"] == "file.txt" && c["kind"] == "modified_content"));
    #[cfg(unix)]
    {
        assert_eq!(dv["data"]["left"]["tree_digest"]["status"], "not_tested");
        assert!(changes.iter().any(|c| {
            c["path"] == "sub/escape"
                && c["kind"] == "non_canonical"
                && c["side"] == "left"
                && c["non_canonical_reason"] == "escaping_or_cyclic_symlink"
        }));
        assert!(changes.iter().any(|c| {
            c["path"] == "sub/a"
                && c["kind"] == "non_canonical"
                && c["side"] == "left"
                && c["non_canonical_reason"] == "escaping_or_cyclic_symlink"
        }));
    }

    // Human-output smoke checks (ensuring all human formatters run cleanly without panicking).
    for args in [
        vec!["inspect", "pin:shared"],
        vec!["ls", "-l", "pin:shared"],
        vec!["diff", "pin:shared", "lock:shared", "--chunks"],
        vec!["config", "check"],
    ] {
        let out = loom_cmd(&store_dir)
            .current_dir(&proj)
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "human smoke `{args:?}` failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn per_0006_review_regressions_empty_dirs_type_changed_chunks_broken_manifest_and_symlink_root() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let paths = StorePaths::from_root(store_dir.clone());

    // 1. Empty directory added/removed MUST flip `identical` and `content_identical` to false (Must-Fix #1).
    let base = tmp.path().join("base");
    fs::create_dir_all(&base).unwrap();
    fs::write(base.join("a.txt"), b"hello").unwrap();
    ingest_directory_with_reason(&paths, &base, Some("base"), None).unwrap();

    let with_empty = tmp.path().join("with-empty");
    fs::create_dir_all(with_empty.join("empty-dir/nested-empty")).unwrap();
    fs::write(with_empty.join("a.txt"), b"hello").unwrap();
    ingest_directory_with_reason(&paths, &with_empty, Some("with-empty"), None).unwrap();

    // Stored-vs-stored empty dir added
    let out = loom_cmd(&store_dir)
        .args(["diff", "pin:base", "pin:with-empty", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v = parse_json_stdout(&out);
    assert_eq!(v["data"]["identical"], false);
    assert_eq!(v["data"]["content_identical"], false);
    assert_eq!(v["data"]["summary"]["added"], 1);
    assert_eq!(v["data"]["changes"][0]["path"], "empty-dir/nested-empty");
    assert_eq!(v["data"]["changes"][0]["right_kind"], "dir");

    // Stored-vs-live empty dir removed
    let out = loom_cmd(&store_dir)
        .args([
            "diff",
            "pin:with-empty",
            &format!("path:{}", base.display()),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v = parse_json_stdout(&out);
    assert_eq!(v["data"]["identical"], false);
    assert_eq!(v["data"]["summary"]["removed"], 1);
    assert_eq!(v["data"]["changes"][0]["left_kind"], "dir");

    // 2. TypeChanged (stored file replaced by live dir with files, and vice versa) under `--chunks`
    //    must account for all live file chunks accurately (Must-Fix #2).
    let dir_side = tmp.path().join("dir-side");
    fs::create_dir_all(dir_side.join("slot")).unwrap();
    let payload_dir = pseudo_random_bytes(200 * 1024, 0x7777);
    fs::write(dir_side.join("slot/inside.bin"), &payload_dir).unwrap();

    let file_side = tmp.path().join("file-side");
    fs::create_dir_all(&file_side).unwrap();
    let payload_file = pseudo_random_bytes(180 * 1024, 0x8888);
    fs::write(file_side.join("slot"), &payload_file).unwrap();

    ingest_directory_with_reason(&paths, &file_side, Some("slot-file"), None).unwrap();
    ingest_directory_with_reason(&paths, &dir_side, Some("slot-dir"), None).unwrap();

    // Stored file -> Live dir (with `slot/inside.bin`)
    let out = loom_cmd(&store_dir)
        .args([
            "diff",
            "pin:slot-file",
            &format!("path:{}", dir_side.display()),
            "--chunks",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let tc1 = parse_json_stdout(&out);
    assert_eq!(tc1["data"]["summary"]["type_changed"], 1);
    assert_eq!(
        tc1["data"]["summary"]["chunks"]["value"]["new_chunk_bytes"],
        payload_dir.len() as u64
    );
    assert_eq!(
        tc1["data"]["summary"]["chunks"]["value"]["removed_chunk_bytes"],
        payload_file.len() as u64
    );

    // Live dir -> Stored file
    let out = loom_cmd(&store_dir)
        .args([
            "diff",
            &format!("path:{}", dir_side.display()),
            "pin:slot-file",
            "--chunks",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let tc2 = parse_json_stdout(&out);
    assert_eq!(tc2["data"]["summary"]["type_changed"], 1);
    assert_eq!(
        tc2["data"]["summary"]["chunks"]["value"]["new_chunk_bytes"],
        payload_file.len() as u64
    );
    assert_eq!(
        tc2["data"]["summary"]["chunks"]["value"]["removed_chunk_bytes"],
        payload_dir.len() as u64
    );

    // 3. Broken `loom.toml` in CWD must NOT block resolving an unrelated unprefixed Tier 1 pin (Should-Fix #6).
    let broken_ws = tmp.path().join("broken-ws");
    fs::create_dir_all(&broken_ws).unwrap();
    fs::write(broken_ws.join("loom.toml"), "this is [not valid toml\n").unwrap();
    let out = loom_cmd(&store_dir)
        .current_dir(&broken_ws)
        .args(["inspect", "base", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "broken loom.toml must not block resolving Tier 1 pin `base`: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let bv = parse_json_stdout(&out);
    assert_eq!(bv["data"]["identity"]["resolved_via"], "pin");

    // 4. Trailing-slash symlink root (`path:<link>/`) must still be rejected with exit 2 (Should-Fix #7).
    #[cfg(unix)]
    {
        let root_link = tmp.path().join("root-symlink");
        make_symlink(base.to_str().unwrap(), &root_link);
        let out = loom_cmd(&store_dir)
            .args([
                "diff",
                "pin:base",
                &format!("path:{}/", root_link.display()),
                "--json",
            ])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        let err_v = parse_json_stdout(&out);
        assert_eq!(err_v["error"]["code"], "loom::checkout::projection");
    }

    // 5. `DiffOptions::start_dir` resolves relative live paths (Should-Fix #7).
    let collector = loom::diag::WarningCollector::new();
    let rel_outcome = loom::tree_inspect::inspect_diff(
        &paths,
        "pin:base",
        "./base",
        &loom::tree_inspect::DiffOptions {
            start_dir: Some(tmp.path().to_path_buf()),
            ..Default::default()
        },
        &collector,
    )
    .unwrap();
    assert!(rel_outcome.data.identical);

    // 6. Emitted Draft 2020-12 JSON Schema constraints match `LoomManifest::load` & `LoomLock::load` (Should-Fix #8).
    let m_schema = loom::config_cmd::build_config_schema(loom::config_cmd::ConfigSchemaTarget::Manifest);
    assert_eq!(
        m_schema["$defs"]["normalizedTreePath"]["not"]["pattern"],
        "(^|/)\\.{1,2}(/|$)"
    );
    let raw_op_schema = m_schema["$defs"]["transform"]["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["properties"]["op"]["const"] == "raw")
        .unwrap();
    assert_eq!(
        raw_op_schema["properties"]["filename"]["not"]["enum"],
        serde_json::json!([".", ".."])
    );
    assert!(
        m_schema["$defs"]["relativePosixPath"]["not"]["anyOf"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["pattern"] == "^\\.(/\\.)*/?$")
    );
}
