use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

use assert_cmd::Command;
use flate2::Compression;
use flate2::write::GzEncoder;
use loom::acquire::AcquisitionLimits;
use loom::catalog::StorePaths;
use loom::error::LoomError;
use loom::ops::{CheckoutOptions, checkout, ingest_directory, pin_artifact, unpin_artifact};
use loom::recipe::{LoomLock, LoomManifest};
use loom::retention::{
    FetchOptions, GcOptions, LockOptions, fetch_manifest, gc_three_tier, lock_manifest,
    store_status,
};
use zip::write::SimpleFileOptions;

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

/// Build a tar archive in memory with regular files, directories, symlinks, and optional backward hardlinks.
enum TarSpec<'a> {
    Dir(&'a str),
    File(&'a str, u32, &'a [u8]),
    Symlink(&'a str, &'a str),
    Hardlink(&'a str, &'a str),
    PaxSparse(&'a str, &'a [u8]),
}

fn build_tar_bytes(specs: &[TarSpec<'_>]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for spec in specs {
        match *spec {
            TarSpec::Dir(path) => {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Directory);
                h.set_size(0);
                h.set_mode(0o755);
                h.set_cksum();
                builder.append_data(&mut h, path, &[][..]).unwrap();
            }
            TarSpec::File(path, mode, data) => {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Regular);
                h.set_size(data.len() as u64);
                h.set_mode(mode);
                h.set_cksum();
                builder.append_data(&mut h, path, data).unwrap();
            }
            TarSpec::Symlink(path, target) => {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_size(0);
                h.set_mode(0o777);
                builder.append_link(&mut h, path, target).unwrap();
            }
            TarSpec::Hardlink(path, target) => {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Link);
                h.set_size(0);
                h.set_mode(0o644);
                builder.append_link(&mut h, path, target).unwrap();
            }
            TarSpec::PaxSparse(path, data) => {
                builder
                    .append_pax_extensions([("GNU.sparse.major", b"1".as_slice())])
                    .unwrap();
                let mut h = tar::Header::new_ustar();
                h.set_entry_type(tar::EntryType::Regular);
                h.set_size(data.len() as u64);
                h.set_mode(0o644);
                h.set_cksum();
                builder.append_data(&mut h, path, data).unwrap();
            }
        }
    }
    builder.into_inner().unwrap()
}

fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(raw).unwrap();
    enc.finish().unwrap()
}

fn zstd_bytes(raw: &[u8]) -> Vec<u8> {
    zstd::stream::encode_all(raw, 1).unwrap()
}

fn build_zip_bytes(files: &[(&str, u32, &[u8])], symlinks: &[(&str, &str)]) -> Vec<u8> {
    let mut cur = std::io::Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut cur);
        for &(name, mode, data) in files {
            let opts = SimpleFileOptions::default()
                .system(zip::System::Unix)
                .compression_method(zip::CompressionMethod::Deflated)
                .unix_permissions(mode);
            zw.start_file(name, opts).unwrap();
            zw.write_all(data).unwrap();
        }
        for &(name, target) in symlinks {
            let opts = SimpleFileOptions::default()
                .system(zip::System::Unix)
                .compression_method(zip::CompressionMethod::Stored);
            zw.add_symlink(name, target, opts).unwrap();
        }
        zw.finish().unwrap();
    }
    cur.into_inner()
}

/// Minimal single-threaded loopback HTTP fixture server for testing `ureq` streaming + tampering.
fn spawn_http_fixture(routes: HashMap<String, Vec<u8>>, expected_requests: usize) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        for _ in 0..expected_requests {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 4096];
            let n = stream.read(&mut req_buf).unwrap();
            let req_str = String::from_utf8_lossy(&req_buf[..n]);
            let path = req_str
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            if let Some(body) = routes.get(path) {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(header.as_bytes()).unwrap();
                stream.write_all(body).unwrap();
            } else {
                stream
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .unwrap();
            }
            let _ = stream.flush();
        }
    });
    (format!("http://{addr}"), handle)
}

#[test]
fn e1_manifest_schema_validation_and_platforms_compatibility() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = StorePaths::from_root(tmp.path().join("store"));
    let proj = tmp.path().join("proj");
    fs::create_dir_all(&proj).unwrap();

    // 1. Reject invalid manifests: unknown field, http://, chained decompressors, gunzip->unzip,
    //    raw->strip_prefix, and `..` local source escape.
    for bad_toml in [
        "schema = 1\nunknown_top = true\n[artifacts.a]\nsource = { path = \"a.bin\" }\ntransforms = [{ op = \"raw\", filename = \"a\" }]\n",
        "schema = 1\n[artifacts.a]\nsource = { url = \"http://insecure.example/a.tar.gz\" }\ntransforms = [{ op = \"gunzip\" }, { op = \"untar\" }]\n",
        "schema = 1\n[artifacts.a]\nsource = { path = \"../escape.tar.gz\" }\ntransforms = [{ op = \"gunzip\" }, { op = \"untar\" }]\n",
        "schema = 1\n[artifacts.a]\nsource = { path = \"a.tar.gz.gz\" }\ntransforms = [{ op = \"gunzip\" }, { op = \"gunzip\" }, { op = \"untar\" }]\n",
        "schema = 1\n[artifacts.a]\nsource = { path = \"a.zip.gz\" }\ntransforms = [{ op = \"gunzip\" }, { op = \"unzip\" }]\n",
        "schema = 1\n[artifacts.a]\nsource = { path = \"a.bin\" }\ntransforms = [{ op = \"raw\", filename = \"a\" }, { op = \"strip_prefix\", prefix = \"x\" }]\n",
    ] {
        let p = proj.join("bad.toml");
        fs::write(&p, bad_toml).unwrap();
        assert!(
            matches!(LoomManifest::load(&p, false), Err(LoomError::RecipeInvalid { .. })),
            "expected RecipeInvalid for:\n{bad_toml}"
        );
    }

    // 2. Linux sysroot archive with `aux.c` + case collision (`Makefile` vs `makefile`):
    //    - Fails fast when `platforms` defaults to all three!
    //    - Succeeds cleanly when `platforms = ["linux"]`, recording exact portability facts!
    let tar_data = build_tar_bytes(&[
        TarSpec::File("include/aux.c", 0o644, b"/* aux */\n"),
        TarSpec::File("include/Makefile", 0o644, b"UPPER\n"),
        TarSpec::File("include/makefile", 0o644, b"lower\n"),
        TarSpec::File("bin/tool", 0o755, b"#!/bin/sh\necho hi\n"),
    ]);
    fs::write(proj.join("sysroot.tar.zst"), zstd_bytes(&tar_data)).unwrap();

    fs::write(
        proj.join("loom.toml"),
        r#"
schema = 1
[artifacts.sysroot]
source = { path = "sysroot.tar.zst" }
transforms = [{ op = "unzstd" }, { op = "untar" }]
"#,
    )
    .unwrap();
    let err = lock_manifest(
        &paths,
        LockOptions {
            manifest_path: Some(proj.join("loom.toml")),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(matches!(err, LoomError::PlatformIncompatible { .. }));

    // Restrict `platforms = ["linux"]` -> locks cleanly even on macOS!
    fs::write(
        proj.join("loom.toml"),
        r#"
schema = 1
[artifacts.sysroot]
platforms = ["linux"]
source = { path = "sysroot.tar.zst" }
transforms = [{ op = "unzstd" }, { op = "untar" }]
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

    let lf = LoomLock::load(&proj.join("loom.lock")).unwrap();
    let art = lf.find("sysroot").unwrap();
    assert!(art.portability.windows_invalid_names);
    assert!(art.portability.case_collisions);
    assert!(!art.portability.has_symlinks);

    // Even on macOS, checking out the clean `:/bin` subtree succeeds!
    let bin_out = tmp.path().join("bin-out");
    checkout(
        &paths,
        "lock:sysroot:/bin",
        &bin_out,
        CheckoutOptions {
            manifest_path: Some(proj.join("loom.toml")),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(fs::read(bin_out.join("tool")).unwrap(), b"#!/bin/sh\necho hi\n");
}

#[test]
fn e2_archive_decoders_equivalence_hardlinks_and_trust_boundaries() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = StorePaths::from_root(tmp.path().join("store"));
    let proj = tmp.path().join("proj");
    fs::create_dir_all(&proj).unwrap();

    let payload = pseudo_random(300_000, 4242);

    // Equivalent TAR (.tar.gz & .tar.zst with root `.` + multi-segment `strip_prefix = "a/b"` +
    // backward hardlink resolved before `subpath`) and ZIP archive.
    let tar_bytes = build_tar_bytes(&[
        TarSpec::Dir("."),
        TarSpec::Dir("a"),
        TarSpec::Dir("a/b"),
        TarSpec::File("a/b/lib/real.bin", 0o755, &payload),
        TarSpec::Hardlink("a/b/bin/alias.bin", "a/b/lib/real.bin"),
        TarSpec::Symlink("a/b/bin/cc", "alias.bin"),
    ]);
    fs::write(proj.join("pkg.tar.gz"), gzip_bytes(&tar_bytes)).unwrap();
    fs::write(proj.join("pkg.tar.zst"), zstd_bytes(&tar_bytes)).unwrap();

    let zip_bytes = build_zip_bytes(
        &[("a/b/bin/alias.bin", 0o100755, &payload)],
        &[("a/b/bin/cc", "alias.bin")],
    );
    fs::write(proj.join("pkg.zip"), &zip_bytes).unwrap();

    fs::write(
        proj.join("loom.toml"),
        r#"
schema = 1
[artifacts.from_gz]
source = { path = "pkg.tar.gz" }
transforms = [
  { op = "gunzip" },
  { op = "untar" },
  { op = "strip_prefix", prefix = "a/b" },
  { op = "subpath", path = "bin" },
]
[artifacts.from_zst]
source = { path = "pkg.tar.zst" }
transforms = [
  { op = "unzstd" },
  { op = "untar" },
  { op = "strip_prefix", prefix = "a/b" },
  { op = "subpath", path = "bin" },
]
[artifacts.from_zip]
source = { path = "pkg.zip" }
transforms = [
  { op = "unzip" },
  { op = "strip_prefix", prefix = "a/b" },
  { op = "subpath", path = "bin" },
]
"#,
    )
    .unwrap();

    let lr = lock_manifest(
        &paths,
        LockOptions {
            manifest_path: Some(proj.join("loom.toml")),
            ..Default::default()
        },
    )
    .unwrap();
    let d_gz = lr.artifacts.iter().find(|a| a.name == "from_gz").unwrap().tree_digest;
    let d_zst = lr.artifacts.iter().find(|a| a.name == "from_zst").unwrap().tree_digest;
    let d_zip = lr.artifacts.iter().find(|a| a.name == "from_zip").unwrap().tree_digest;
    assert_eq!(d_gz, d_zst);
    assert_eq!(d_gz, d_zip, "TAR (with backward hardlink) and ZIP must yield identical TreeDigest");

    // Trust-boundary rejections:
    // (a) PAX GNU.sparse.* rejected
    let sparse_tar = build_tar_bytes(&[TarSpec::PaxSparse("big.img", b"fake sparse")]);
    fs::write(proj.join("sparse.tar"), &sparse_tar).unwrap();
    fs::write(
        proj.join("bad-sparse.toml"),
        "schema = 1\n[artifacts.s]\nsource = { path = \"sparse.tar\" }\ntransforms = [{ op = \"untar\" }]\n",
    )
    .unwrap();
    assert!(matches!(
        lock_manifest(
            &paths,
            LockOptions {
                manifest_path: Some(proj.join("bad-sparse.toml")),
                ..Default::default()
            }
        ),
        Err(LoomError::ArchiveViolation { .. })
    ));

    // (b) Forward-referencing TAR hardlink rejected
    let fwd_tar = build_tar_bytes(&[
        TarSpec::Hardlink("alias", "real"),
        TarSpec::File("real", 0o644, b"data"),
    ]);
    fs::write(proj.join("fwd.tar"), &fwd_tar).unwrap();
    fs::write(
        proj.join("bad-fwd.toml"),
        "schema = 1\n[artifacts.f]\nsource = { path = \"fwd.tar\" }\ntransforms = [{ op = \"untar\" }]\n",
    )
    .unwrap();
    assert!(matches!(
        lock_manifest(
            &paths,
            LockOptions {
                manifest_path: Some(proj.join("bad-fwd.toml")),
                ..Default::default()
            }
        ),
        Err(LoomError::ArchiveViolation { .. })
    ));

    // (c) Duplicate archive entries rejected
    let dup_tar = build_tar_bytes(&[
        TarSpec::File("dup.txt", 0o644, b"one"),
        TarSpec::File("dup.txt", 0o644, b"two"),
    ]);
    fs::write(proj.join("dup.tar"), &dup_tar).unwrap();
    fs::write(
        proj.join("bad-dup.toml"),
        "schema = 1\n[artifacts.d]\nsource = { path = \"dup.tar\" }\ntransforms = [{ op = \"untar\" }]\n",
    )
    .unwrap();
    assert!(matches!(
        lock_manifest(
            &paths,
            LockOptions {
                manifest_path: Some(proj.join("bad-dup.toml")),
                ..Default::default()
            }
        ),
        Err(LoomError::ArchiveViolation { .. })
    ));

    // (d) Trailing non-gzip garbage after gzip EOF rejected!
    let mut bad_gz = gzip_bytes(&build_tar_bytes(&[TarSpec::File("ok.txt", 0o644, b"ok")]));
    bad_gz.extend_from_slice(b"TRAILING_GARBAGE_UNHASHED");
    fs::write(proj.join("trailing.tar.gz"), &bad_gz).unwrap();
    fs::write(
        proj.join("bad-gz.toml"),
        "schema = 1\n[artifacts.g]\nsource = { path = \"trailing.tar.gz\" }\ntransforms = [{ op = \"gunzip\" }, { op = \"untar\" }]\n",
    )
    .unwrap();
    assert!(
        lock_manifest(
            &paths,
            LockOptions {
                manifest_path: Some(proj.join("bad-gz.toml")),
                ..Default::default()
            }
        )
        .is_err()
    );

    // (e) Entry-count bomb rejected
    let bomb_tar = build_tar_bytes(&[
        TarSpec::File("a", 0o644, b"1"),
        TarSpec::File("b", 0o644, b"2"),
        TarSpec::File("c", 0o644, b"3"),
    ]);
    fs::write(proj.join("bomb.tar"), &bomb_tar).unwrap();
    fs::write(
        proj.join("bad-bomb.toml"),
        "schema = 1\n[artifacts.b]\nsource = { path = \"bomb.tar\" }\ntransforms = [{ op = \"untar\" }]\n",
    )
    .unwrap();
    let tiny_limits = AcquisitionLimits {
        max_entries: 2,
        ..Default::default()
    };
    assert!(matches!(
        lock_manifest(
            &paths,
            LockOptions {
                manifest_path: Some(proj.join("bad-bomb.toml")),
                limits: tiny_limits,
                ..Default::default()
            }
        ),
        Err(LoomError::ArchiveViolation { .. })
    ));
}

#[test]
fn e3_e4_http_wipe_rebuild_autofetch_and_disambiguation() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = StorePaths::from_root(tmp.path().join("store"));
    let proj = tmp.path().join("proj");
    fs::create_dir_all(&proj).unwrap();

    let v1_body = gzip_bytes(&build_tar_bytes(&[
        TarSpec::File("sdk-1/bin/hello", 0o755, b"#!/bin/sh\necho v1\n"),
        TarSpec::File("sdk-1/data.bin", 0o644, &pseudo_random(200_000, 11)),
    ]));
    let zip_body = build_zip_bytes(&[("tool.txt", 0o100644, b"zip-payload")], &[]);

    let mut routes = HashMap::new();
    routes.insert("/sdk-1.tar.gz".to_owned(), v1_body.clone());
    routes.insert("/tool.zip".to_owned(), zip_body.clone());

    // Expect 4 HTTP requests: 2 during `loom lock`, 2 after store wipe during `loom checkout`/`fetch`
    let (base_url, handle) = spawn_http_fixture(routes, 4);

    fs::write(
        proj.join("loom.toml"),
        format!(
            r#"
schema = 1
[artifacts.sdk]
source = {{ url = "{base_url}/sdk-1.tar.gz" }}
transforms = [{{ op = "gunzip" }}, {{ op = "untar" }}, {{ op = "strip_prefix", prefix = "sdk-1" }}]

[artifacts.ziptool]
source = {{ url = "{base_url}/tool.zip" }}
transforms = [{{ op = "unzip" }}]
"#
        ),
    )
    .unwrap();

    let test_limits = AcquisitionLimits {
        allow_http_for_tests: true,
        ..Default::default()
    };

    let lr = lock_manifest(
        &paths,
        LockOptions {
            manifest_path: Some(proj.join("loom.toml")),
            limits: test_limits.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    let expected_sdk_digest = lr.artifacts.iter().find(|a| a.name == "sdk").unwrap().tree_digest;

    // Wipe `~/.loom/store` completely!
    fs::remove_dir_all(&paths.root).unwrap();

    // `--offline` fails closed on cold store
    assert!(matches!(
        checkout(
            &paths,
            "sdk",
            &tmp.path().join("offline-out"),
            CheckoutOptions {
                manifest_path: Some(proj.join("loom.toml")),
                offline: true,
                limits: test_limits.clone(),
                ..Default::default()
            }
        ),
        Err(LoomError::OfflineMiss { .. })
    ));

    // Online checkout auto-fetches from HTTP and verifies exact locked TreeDigest!
    let out = tmp.path().join("rebuilt-sdk");
    let co = checkout(
        &paths,
        "sdk",
        &out,
        CheckoutOptions {
            manifest_path: Some(proj.join("loom.toml")),
            limits: test_limits.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(co.root_tree_digest, expected_sdk_digest);
    assert_eq!(fs::read(out.join("bin/hello")).unwrap(), b"#!/bin/sh\necho v1\n");

    // Fetch `ziptool` (HTTP ZIP spool path!)
    let fr = fetch_manifest(
        &paths,
        FetchOptions {
            manifest_path: Some(proj.join("loom.toml")),
            artifact: Some("ziptool".into()),
            frozen: true,
            limits: test_limits.clone(),
        },
    )
    .unwrap();
    assert_eq!(fr.artifacts.len(), 1);
    assert!(!fr.artifacts[0].cache_hit);

    handle.join().unwrap();

    // Pin-vs-`loom.lock` ambiguity check: create a different local pin also named `sdk`!
    let alt_dir = tmp.path().join("alt-sdk");
    fs::create_dir_all(&alt_dir).unwrap();
    fs::write(alt_dir.join("different.txt"), b"different").unwrap();
    ingest_directory(&paths, &alt_dir, Some("sdk")).unwrap();

    // With CWD inside `proj`, bare `sdk` MUST fail closed with `AmbiguousRef`!
    // (Use a child CLI call with `current_dir(&proj)` to avoid mutating test process CWD!)
    let mut cmd = Command::cargo_bin("loom").unwrap();
    // Rewrite loom.toml source to local path for CLI (production CLI forbids http://)
    fs::write(proj.join("sdk-local.tar.gz"), &v1_body).unwrap();
    fs::write(
        proj.join("loom.toml"),
        r#"
schema = 1
[artifacts.sdk]
source = { path = "sdk-local.tar.gz" }
transforms = [{ op = "gunzip" }, { op = "untar" }, { op = "strip_prefix", prefix = "sdk-1" }]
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

    let ambig_out = tmp.path().join("ambig-out");
    cmd.current_dir(&proj)
        .arg("--store")
        .arg(&paths.root)
        .args(["checkout", "sdk", ambig_out.to_str().unwrap()])
        .assert()
        .failure();

    // Explicit `pin:sdk` and `lock:sdk` disambiguate cleanly!
    let pin_out = tmp.path().join("pin-out");
    Command::cargo_bin("loom")
        .unwrap()
        .current_dir(&proj)
        .arg("--store")
        .arg(&paths.root)
        .args(["checkout", "pin:sdk", pin_out.to_str().unwrap()])
        .assert()
        .success();
    assert_eq!(fs::read(pin_out.join("different.txt")).unwrap(), b"different");

    let lock_out = tmp.path().join("lock-out");
    Command::cargo_bin("loom")
        .unwrap()
        .current_dir(&proj)
        .arg("--store")
        .arg(&paths.root)
        .args(["checkout", "lock:sdk", lock_out.to_str().unwrap()])
        .assert()
        .success();
    assert_eq!(fs::read(lock_out.join("bin/hello")).unwrap(), b"#!/bin/sh\necho v1\n");
}

#[test]
fn e5_e6_three_tier_durability_gdsf_bands_and_status_byte_accounting() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = StorePaths::from_root(tmp.path().join("store"));
    let proj_a = tmp.path().join("proj-a");
    let proj_b = tmp.path().join("proj-b");
    fs::create_dir_all(&proj_a).unwrap();
    fs::create_dir_all(&proj_b).unwrap();

    // Shared 200 KiB chunk + unique 200 KiB chunks per version
    let shared_chunk = pseudo_random(200_000, 100);
    let uniq_a = pseudo_random(200_000, 201);
    let uniq_b = pseudo_random(200_000, 202);
    let uniq_local = pseudo_random(200_000, 203);

    let tar_a = build_tar_bytes(&[
        TarSpec::File("shared.bin", 0o644, &shared_chunk),
        TarSpec::File("uniq_a.bin", 0o644, &uniq_a),
    ]);
    let tar_b = build_tar_bytes(&[
        TarSpec::File("shared.bin", 0o644, &shared_chunk),
        TarSpec::File("uniq_b.bin", 0o644, &uniq_b),
    ]);
    fs::write(proj_a.join("a.tar"), &tar_a).unwrap();
    fs::write(proj_b.join("b.tar"), &tar_b).unwrap();

    fs::write(
        proj_a.join("loom.toml"),
        "schema = 1\n[artifacts.a]\nsource = { path = \"a.tar\" }\ntransforms = [{ op = \"untar\" }]\n",
    )
    .unwrap();
    fs::write(
        proj_b.join("loom.toml"),
        "schema = 1\n[artifacts.b]\nsource = { path = \"b.tar\" }\ntransforms = [{ op = \"untar\" }]\n",
    )
    .unwrap();

    lock_manifest(
        &paths,
        LockOptions {
            manifest_path: Some(proj_a.join("loom.toml")),
            ..Default::default()
        },
    )
    .unwrap();
    let lb = lock_manifest(
        &paths,
        LockOptions {
            manifest_path: Some(proj_b.join("loom.toml")),
            ..Default::default()
        },
    )
    .unwrap();
    let b_sid = lb.artifacts[0].snapshot_id.clone().unwrap();

    // Create an unnamed local snapshot (Tier 3 Band B)
    let local_dir = tmp.path().join("local-band-b");
    fs::create_dir_all(&local_dir).unwrap();
    fs::write(local_dir.join("local.bin"), &uniq_local).unwrap();
    let local_ing = ingest_directory(&paths, &local_dir, None).unwrap();

    // Pin `a`'s snapshot explicitly into Tier 1 as `pinned-a`? Instead let's check status first
    // while `proj_a` and `proj_b` are BOTH live Tier 2 workspaces!
    let status1 = store_status(&paths).unwrap();
    assert_eq!(status1.tier2_workspaces.len(), 2);
    // Each workspace has 400_000 logical bytes, but ONLY 200_000 unique/reclaimable bytes (because `shared.bin` is shared)!
    for ws in &status1.tier2_workspaces {
        assert!(ws.live);
        assert_eq!(ws.logical_bytes, 400_000);
        assert_eq!(ws.unique_reclaimable_bytes, 200_000);
    }
    assert_eq!(status1.tier3_cache.len(), 1);
    assert_eq!(status1.tier3_cache[0].unique_reclaimable_bytes, 200_000);

    // Delete `proj_b/loom.lock` -> `b` drops from Tier 2 into Tier 3 Band A!
    fs::remove_file(proj_b.join("loom.lock")).unwrap();

    // Run GC with budget = 250_000 B:
    // Band A (`b`, 200_000 evictable B) + Band B (`local`, 200_000 B) = 400_000 B > 250_000 B.
    // Band A MUST be evicted FIRST, leaving Band B (`local_ing`) retained at 200_000 B <= 250_000 B!
    // AND `shared.bin` (shared with live `proj_a`) MUST survive!
    let gc1 = gc_three_tier(
        &paths,
        GcOptions {
            cache_budget_override: Some(250_000),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(gc1.stale_lockfile_rows_pruned, 1);
    assert_eq!(gc1.tier3_band_a_evicted, 1);
    assert_eq!(gc1.tier3_band_b_evicted, 0, "Band A must evict before Band B");
    assert_eq!(gc1.tier3_retained, 1);
    assert_eq!(gc1.base.bytes_freed, 200_000, "exact unique bytes of `b` freed, shared chunk kept!");

    // Confirm `proj_a` still checks out bit-for-bit (shared chunk preserved)!
    let out_a = tmp.path().join("out-a");
    checkout(
        &paths,
        "a",
        &out_a,
        CheckoutOptions {
            manifest_path: Some(proj_a.join("loom.toml")),
            offline: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(fs::read(out_a.join("shared.bin")).unwrap(), shared_chunk);

    // Confirm `local_ing` (Band B) survived!
    let out_local = tmp.path().join("out-local");
    checkout(
        &paths,
        local_ing.snapshot_id.as_str(),
        &out_local,
        CheckoutOptions::default(),
    )
    .unwrap();
    assert_eq!(fs::read(out_local.join("local.bin")).unwrap(), uniq_local);

    // Pin `local_ing` into Tier 1, then run `--prune-cache`: Tier 1 pin AND Tier 2 live `proj_a` both survive!
    pin_artifact(&paths, local_ing.snapshot_id.as_str(), Some("keep-local")).unwrap();
    let gc2 = gc_three_tier(
        &paths,
        GcOptions {
            prune_cache: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(gc2.base.snapshots_removed, 0);
    unpin_artifact(&paths, "keep-local").unwrap();
    let gc3 = gc_three_tier(
        &paths,
        GcOptions {
            prune_cache: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(gc3.base.snapshots_removed, 1);
    assert_eq!(gc3.base.bytes_freed, 200_000);

    // Verify `loom status` CLI runs cleanly
    Command::cargo_bin("loom")
        .unwrap()
        .arg("--store")
        .arg(&paths.root)
        .arg("status")
        .assert()
        .success();

    let _ = b_sid;
}

#[test]
fn per_0002_review_regressions_bombs_redirects_frozen_hysteresis_and_journal_status() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = StorePaths::from_root(tmp.path().join("store"));
    let proj = tmp.path().join("proj");
    fs::create_dir_all(&proj).unwrap();

    // 1. RFC 3986 redirect URL resolver edge cases
    assert_eq!(
        loom::acquire::resolve_redirect_url("https://a.example/dir/f.tar.gz", "//cdn.other/x.tar.gz")
            .unwrap(),
        "https://cdn.other/x.tar.gz"
    );
    assert_eq!(
        loom::acquire::resolve_redirect_url("https://a.example", "v2/f.tar.gz").unwrap(),
        "https://a.example/v2/f.tar.gz"
    );
    assert_eq!(
        loom::acquire::resolve_redirect_url("https://a.example/dl?next=x/y/z", "v2.tar.gz").unwrap(),
        "https://a.example/v2.tar.gz"
    );
    assert_eq!(
        loom::acquire::resolve_redirect_url("https://a.example/p", "HTTP://evil.example/x").unwrap(),
        "http://evil.example/x"
    );

    // 2. Reject `subpath` before `strip_prefix`
    let bad_order = proj.join("bad-order.toml");
    fs::write(
        &bad_order,
        "schema = 1\n[artifacts.a]\nsource = { path = \"a.tar\" }\ntransforms = [{ op = \"untar\" }, { op = \"subpath\", path = \"bin\" }, { op = \"strip_prefix\", prefix = \"x\" }]\n",
    )
    .unwrap();
    assert!(matches!(
        LoomManifest::load(&bad_order, false),
        Err(LoomError::RecipeInvalid { .. })
    ));

    // 3. Decompression zero-bomb AFTER tar end-of-archive is caught by outer BombGuardedReader!
    let mut padded_tar = build_tar_bytes(&[TarSpec::File("tiny.txt", 0o644, b"hi")]);
    padded_tar.resize(padded_tar.len() + 512 * 1024, 0u8); // 512 KiB of compressed zeros
    fs::write(proj.join("zerobomb.tar.gz"), gzip_bytes(&padded_tar)).unwrap();
    fs::write(
        proj.join("zb.toml"),
        "schema = 1\n[artifacts.zb]\nsource = { path = \"zerobomb.tar.gz\" }\ntransforms = [{ op = \"gunzip\" }, { op = \"untar\" }]\n",
    )
    .unwrap();
    let bomb_limits = AcquisitionLimits {
        max_uncompressed_bytes: 64 * 1024,
        ..Default::default()
    };
    assert!(matches!(
        lock_manifest(
            &paths,
            LockOptions {
                manifest_path: Some(proj.join("zb.toml")),
                limits: bomb_limits,
                ..Default::default()
            }
        ),
        Err(LoomError::ArchiveViolation { .. })
    ));

    // 4. `raw` + `gunzip` & HTTP tampered-byte rejection
    let raw_gz = gzip_bytes(b"#!/bin/sh\necho rawtool\n");
    let mut routes = HashMap::new();
    routes.insert("/raw.gz".to_owned(), raw_gz.clone());
    // Serve TAMPERED bytes on the second request!
    let (base_url, h1) = spawn_http_fixture(routes, 1);
    fs::write(
        proj.join("raw.toml"),
        format!(
            "schema = 1\n[artifacts.rawtool]\nsource = {{ url = \"{base_url}/raw.gz\" }}\ntransforms = [{{ op = \"gunzip\" }}, {{ op = \"raw\", filename = \"rawtool\", executable = true }}]\n"
        ),
    )
    .unwrap();
    let test_limits = AcquisitionLimits {
        allow_http_for_tests: true,
        ..Default::default()
    };
    lock_manifest(
        &paths,
        LockOptions {
            manifest_path: Some(proj.join("raw.toml")),
            limits: test_limits.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    h1.join().unwrap();

    // Tamper upstream bytes (valid gzip with DIFFERENT payload -> same length or different digest)
    // and wipe store -> fetch MUST fail with DigestMismatch / ArchiveViolation!
    let mut bad_routes = HashMap::new();
    let tampered = gzip_bytes(b"#!/bin/sh\necho EVIL_00\n");
    bad_routes.insert("/raw.gz".to_owned(), tampered);
    let (bad_url, h2) = spawn_http_fixture(bad_routes, 1);
    let lock_text = fs::read_to_string(proj.join("loom.lock"))
        .unwrap()
        .replace(&base_url, &bad_url);
    let toml_text = fs::read_to_string(proj.join("raw.toml"))
        .unwrap()
        .replace(&base_url, &bad_url);
    fs::write(proj.join("raw.toml"), &toml_text).unwrap();
    // Re-compute matching recipe_digest for the bad_url in lockfile so fetch proceeds to HTTP!
    let m_bad = LoomManifest::load(&proj.join("raw.toml"), true).unwrap();
    let mut lf_bad = LoomLock::load(&proj.join("loom.lock")).unwrap();
    lf_bad.artifacts[0].recipe_digest = m_bad.artifacts["rawtool"].recipe_digest.clone();
    if let loom::recipe::LockedSource::Https { ref mut url, .. } = lf_bad.artifacts[0].source {
        *url = format!("{bad_url}/raw.gz");
    }
    lf_bad.write_atomic(&proj.join("loom.lock")).unwrap();
    let _ = lock_text;
    fs::remove_dir_all(&paths.root).unwrap();
    let tamper_err = fetch_manifest(
        &paths,
        FetchOptions {
            manifest_path: Some(proj.join("raw.toml")),
            frozen: true,
            limits: test_limits,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(matches!(
        tamper_err,
        LoomError::DigestMismatch { .. } | LoomError::ArchiveViolation { .. }
    ));
    h2.join().unwrap();

    // 5. `--frozen` rejects extra removed artifact in `loom.lock` even when `--artifact` is scoped!
    let proj_f = tmp.path().join("proj-frozen");
    fs::create_dir_all(&proj_f).unwrap();
    fs::write(proj_f.join("one.bin"), b"one").unwrap();
    fs::write(proj_f.join("two.bin"), b"two").unwrap();
    fs::write(
        proj_f.join("loom.toml"),
        "schema = 1\n[artifacts.one]\nsource = { path = \"one.bin\" }\ntransforms = [{ op = \"raw\", filename = \"one\" }]\n[artifacts.two]\nsource = { path = \"two.bin\" }\ntransforms = [{ op = \"raw\", filename = \"two\" }]\n",
    )
    .unwrap();
    lock_manifest(
        &paths,
        LockOptions {
            manifest_path: Some(proj_f.join("loom.toml")),
            ..Default::default()
        },
    )
    .unwrap();
    // Remove `two` from `loom.toml` without re-running `loom lock`
    fs::write(
        proj_f.join("loom.toml"),
        "schema = 1\n[artifacts.one]\nsource = { path = \"one.bin\" }\ntransforms = [{ op = \"raw\", filename = \"one\" }]\n",
    )
    .unwrap();
    assert!(matches!(
        fetch_manifest(
            &paths,
            FetchOptions {
                manifest_path: Some(proj_f.join("loom.toml")),
                artifact: Some("one".into()),
                frozen: true,
                ..Default::default()
            }
        ),
        Err(LoomError::LockfileDrift { .. })
    ));

    // Re-running `loom lock` prunes `two` from `lockfile_roots` cleanly!
    lock_manifest(
        &paths,
        LockOptions {
            manifest_path: Some(proj_f.join("loom.toml")),
            ..Default::default()
        },
    )
    .unwrap();
    let st = store_status(&paths).unwrap();
    let ws = st
        .tier2_workspaces
        .iter()
        .find(|w| w.lockfile_path == fs::canonicalize(&proj_f).unwrap().join("loom.lock"))
        .unwrap();
    assert_eq!(ws.artifact_count, 1);

    // 6. Opportunistic auto-GC hysteresis + `protect_snapshot` counted in `U`:
    //    Set store config budget = 300 KiB (`high_water = 330 KiB`, `low_water = 270 KiB`).
    //    Ingest two 200 KiB unnamed snapshots: first stays (200 KiB <= 330 KiB); second brings
    //    physical `U` to 400 KiB > 330 KiB -> auto-GC evicts the FIRST snapshot while protecting
    //    the newly created SECOND snapshot, ending at 200 KiB <= 270 KiB!
    let auto_store = StorePaths::from_root(tmp.path().join("auto-gc-store"));
    auto_store.ensure_layout().unwrap();
    fs::write(
        auto_store.root.join("config.toml"),
        "[cache]\nbudget = \"300KiB\"\nauto_gc = true\n",
    )
    .unwrap();
    let d1 = tmp.path().join("d1");
    let d2 = tmp.path().join("d2");
    fs::create_dir_all(&d1).unwrap();
    fs::create_dir_all(&d2).unwrap();
    fs::write(d1.join("f1.bin"), pseudo_random(200 * 1024, 111)).unwrap();
    fs::write(d2.join("f2.bin"), pseudo_random(200 * 1024, 222)).unwrap();

    let s1 = ingest_directory(&auto_store, &d1, None).unwrap();
    assert_eq!(store_status(&auto_store).unwrap().tier3_cache.len(), 1);
    let s2 = ingest_directory(&auto_store, &d2, None).unwrap();
    let st_after = store_status(&auto_store).unwrap();
    assert_eq!(
        st_after.tier3_cache.len(),
        1,
        "auto-GC must evict old Tier 3 snapshot when new protected snapshot pushes U over 1.10x budget"
    );
    assert_eq!(st_after.tier3_cache[0].snapshot_id, s2.snapshot_id);
    assert_ne!(st_after.tier3_cache[0].snapshot_id, s1.snapshot_id);

    // 7. `store_status` includes active `.loom-journal` snapshot in Tier 1 (not Tier 3)!
    let j_store = StorePaths::from_root(tmp.path().join("journal-status-store"));
    let j_ws = tmp.path().join("j-ws");
    fs::create_dir_all(&j_ws).unwrap();
    fs::write(j_ws.join("f.bin"), pseudo_random(100_000, 333)).unwrap();
    let _ = loom::sync::sync_directory(
        &j_store,
        &j_ws,
        loom::sync::SyncOptions {
            crash_at: Some(loom::sync::CrashPoint::AfterDbCommit),
            ..Default::default()
        },
    )
    .unwrap_err();
    let j_status = store_status(&j_store).unwrap();
    assert_eq!(j_status.tier1_pins.len(), 1);
    assert_eq!(j_status.tier1_pins[0].state, "in_flight");
    assert_eq!(j_status.tier3_cache.len(), 0);
    assert_eq!(j_status.tier1_protected_bytes, 100_000);
}
