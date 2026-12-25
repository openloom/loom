use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use rayon::prelude::*;
use rusqlite::params;

use crate::acquire::AcquisitionLimits;
use crate::blob::{BlobStore, CloneOutcome, LooseBlobStore};
use crate::catalog::{Catalog, SnapshotRow, StorePaths, unix_now};
use crate::chunker::chunk_and_store_file;
use crate::error::{LoomError, Result};
use crate::fs_meta::probe_volume_sensitivity;
use crate::journal::list_journal_files;
use crate::meta::{
    MetaObject, MetaPin, PinState, SnapshotMetaExport, read_meta_file, remove_meta_file,
    write_meta_atomic,
};
use crate::recipe::LoomManifest;
use crate::retention::{
    GcOptions, fetch_one_locked_under_excl, find_complete_cached_snapshot, gc_three_tier,
    load_and_verify_lockfile, opportunistic_auto_gc_locked, parse_recipe_digest_bytes,
};
use crate::sync::run_startup_recovery_if_needed;
use crate::wire::{
    ChunkDigest, ChunkMap, FileDigest, KIND_CHUNK_MAP, KIND_TREE, MAX_TREE_DEPTH, MapDigest,
    ParsedRef, RefTarget, ResolvedSymlinkTarget, SnapshotId, Tree, TreeDigest, TreeEntry,
    TreeEntryKind, check_directory_portability, parse_ref, resolve_symlink_in_tree,
    validate_identifier, validate_tier_a_name, validate_tree_symlinks,
    validate_wire_symlink_target,
};

#[derive(Debug, Clone)]
pub struct IngestReport {
    pub snapshot_id: SnapshotId,
    pub root_tree_digest: TreeDigest,
    pub pin_name: Option<String>,
    pub files: u64,
    pub directories: u64,
    pub symlinks: u64,
    pub logical_bytes: u64,
    pub new_chunk_bytes: u64,
    pub reused_chunk_bytes: u64,
    pub elapsed_ms: u128,
}

#[derive(Debug, Clone, Default)]
pub struct CheckoutOptions {
    pub manifest_path: Option<PathBuf>,
    pub offline: bool,
    pub frozen: bool,
    pub verify: bool,
    pub limits: AcquisitionLimits,
}

#[derive(Debug, Clone)]
pub struct CheckoutReport {
    pub root_tree_digest: TreeDigest,
    pub snapshot_id: Option<SnapshotId>,
    pub cloned_files: u64,
    pub cloned_bytes: u64,
    pub copied_files: u64,
    pub copied_bytes: u64,
    pub assembled_files: u64,
    pub assembled_bytes: u64,
    pub empty_files: u64,
    pub symlinks: u64,
    pub directories: u64,
    pub elapsed_ms: u128,
}

impl CheckoutReport {
    pub fn new(root_tree_digest: TreeDigest, snapshot_id: Option<SnapshotId>) -> Self {
        Self {
            root_tree_digest,
            snapshot_id,
            cloned_files: 0,
            cloned_bytes: 0,
            copied_files: 0,
            copied_bytes: 0,
            assembled_files: 0,
            assembled_bytes: 0,
            empty_files: 0,
            symlinks: 0,
            directories: 0,
            elapsed_ms: 0,
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct VerifyReport {
    pub objects_checked: usize,
    pub chunks_checked: usize,
    pub meta_files_checked: usize,
    pub tree_edges_checked: usize,
    pub map_chunks_checked: usize,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct GcReport {
    pub dry_run: bool,
    pub snapshots_removed: usize,
    pub objects_removed: usize,
    pub chunks_removed: usize,
    pub stale_meta_removed: usize,
    pub tmp_files_removed: usize,
    pub bytes_freed: u64,
}

/// Internal representation of an ingested directory tree ready for commit.
pub(crate) struct BuiltIngest {
    pub root_tree_digest: TreeDigest,
    pub trees: Vec<(TreeDigest, Tree, Vec<u8>)>,
    pub maps: Vec<(MapDigest, ChunkMap, Vec<u8>)>,
    pub snapshot_maps: Vec<(FileDigest, MapDigest)>,
    pub files: u64,
    pub directories: u64,
    pub symlinks: u64,
    pub logical_bytes: u64,
    pub new_chunk_bytes: u64,
    pub reused_chunk_bytes: u64,
}

pub fn ingest_directory(
    paths: &StorePaths,
    source_dir: &Path,
    name: Option<&str>,
) -> Result<IngestReport> {
    ingest_directory_with_reason(paths, source_dir, name, None)
}

pub fn ingest_directory_with_reason(
    paths: &StorePaths,
    source_dir: &Path,
    name: Option<&str>,
    reason: Option<&str>,
) -> Result<IngestReport> {
    let started = Instant::now();
    if let Some(tag) = name {
        validate_identifier(tag)?;
    }
    if reason.is_some() && name.is_none() {
        return Err(LoomError::InvalidIdentifier {
            value: "--reason".to_owned(),
            reason: "`--reason` requires `--name` on `loom ingest` (unnamed snapshots are Tier 3 cache, not pins)".to_owned(),
        });
    }
    let normalized_reason = match reason {
        Some(r) => Some(crate::meta::validate_pin_reason(r)?),
        None => None,
    };

    let meta = fs::symlink_metadata(source_dir)?;
    if !meta.file_type().is_dir() {
        return Err(LoomError::Projection {
            path: source_dir.display().to_string(),
            reason: "ingest source must be a directory (not a file or symlink)".to_owned(),
        });
    }

    // RFC 0002 §5: Reject source directories overlapping with `~/.loom/store`.
    let canonical_src = fs::canonicalize(source_dir)?;
    let canonical_store = fs::canonicalize(&paths.root).unwrap_or_else(|_| paths.root.clone());
    if canonical_src == canonical_store
        || canonical_src.starts_with(&canonical_store)
        || canonical_store.starts_with(&canonical_src)
    {
        return Err(LoomError::Projection {
            path: source_dir.display().to_string(),
            reason: format!(
                "ingest source overlaps with Loom store `{}`",
                canonical_store.display()
            ),
        });
    }

    let lock = paths.acquire_exclusive()?;
    run_startup_recovery_if_needed(paths, &lock)?;
    let mut cat = Catalog::open_writable(&paths.catalog_path)?;

    if let Some(tag) = name
        && cat.pin_name_is_taken(tag)?
    {
        return Err(LoomError::PinAlreadyExists {
            name: tag.to_owned(),
        });
    }

    let blob_store = LooseBlobStore::new(paths.chunks_dir.clone(), paths.tmp_dir.clone())?;
    let built = walk_and_chunk_directory(source_dir, &blob_store)?;

    let snapshot_id = SnapshotId::generate();
    let now = unix_now();
    let snap = SnapshotRow {
        snapshot_id: snapshot_id.clone(),
        root_tree_digest: built.root_tree_digest,
        origin: "local_ingest".to_owned(),
        created_at: now,
        logical_bytes: built.logical_bytes,
        recipe_digest: None,
        source_summary: Some(source_dir.display().to_string()),
    };

    let pin = name.map(|tag| MetaPin {
        name: Some(tag.to_owned()),
        state: PinState::Active,
        op_uuid: None,
        pinned_at: now,
        reason: normalized_reason.clone(),
    });

    // Strict write-order invariant (RFC 0002 §4): chunks -> durability barrier (.meta or
    // batch `F_FULLFSYNC` on `chunks_dir`) -> SQLite last.
    if let Some(ref p) = pin {
        let export = build_meta_from_built(&snap, &built, vec![p.clone()], 1);
        write_meta_atomic(&paths.tmp_dir, &paths.snapshots_dir, &export)?;
    } else {
        crate::fs_meta::sync_dir_barrier(&paths.chunks_dir)?;
    }

    cat.commit_snapshot(
        &snap,
        &built.trees,
        &built.maps,
        &built.snapshot_maps,
        pin.as_ref(),
    )?;

    // Opportunistic bounded auto-GC reusing our already-held `ExclusiveLock`.
    opportunistic_auto_gc_locked(paths, &mut cat, &blob_store, Some(snapshot_id.clone()))?;

    Ok(IngestReport {
        snapshot_id,
        root_tree_digest: built.root_tree_digest,
        pin_name: name.map(str::to_owned),
        files: built.files,
        directories: built.directories,
        symlinks: built.symlinks,
        logical_bytes: built.logical_bytes,
        new_chunk_bytes: built.new_chunk_bytes,
        reused_chunk_bytes: built.reused_chunk_bytes,
        elapsed_ms: started.elapsed().as_millis(),
    })
}

pub(crate) fn build_meta_from_built(
    snap: &SnapshotRow,
    built: &BuiltIngest,
    pins: Vec<MetaPin>,
    generation: u64,
) -> SnapshotMetaExport {
    let mut objects = Vec::with_capacity(built.trees.len() + built.maps.len());
    for (td, _, bytes) in &built.trees {
        objects.push(MetaObject {
            kind: KIND_TREE,
            digest: *td.as_bytes(),
            bytes: bytes.clone(),
        });
    }
    for (md, _, bytes) in &built.maps {
        objects.push(MetaObject {
            kind: KIND_CHUNK_MAP,
            digest: *md.as_bytes(),
            bytes: bytes.clone(),
        });
    }
    SnapshotMetaExport {
        generation,
        snapshot_id: snap.snapshot_id.clone(),
        root_tree_digest: snap.root_tree_digest,
        origin: snap.origin.clone(),
        created_at: snap.created_at,
        logical_bytes: snap.logical_bytes,
        recipe_digest: snap.recipe_digest,
        source_summary: snap.source_summary.clone(),
        pins,
        snapshot_maps: built.snapshot_maps.clone(),
        objects,
    }
}

struct DiscoveredFile {
    abs_path: PathBuf,
    rel_dir: Vec<String>,
    name: String,
    executable: bool,
    size: u64,
}

struct DiscoveredDir {
    rel_path: Vec<String>,
    symlinks: Vec<(String, String)>,
    child_dirs: Vec<String>,
}

pub(crate) fn walk_and_chunk_directory(
    source_dir: &Path,
    blob_store: &dyn BlobStore,
) -> Result<BuiltIngest> {
    let mut dirs: BTreeMap<Vec<String>, DiscoveredDir> = BTreeMap::new();
    let mut files: Vec<DiscoveredFile> = Vec::new();
    let mut symlink_count: u64 = 0;

    fn visit(
        abs_dir: &Path,
        rel_dir: &mut Vec<String>,
        depth: usize,
        dirs: &mut BTreeMap<Vec<String>, DiscoveredDir>,
        files: &mut Vec<DiscoveredFile>,
        symlink_count: &mut u64,
    ) -> Result<()> {
        if depth > MAX_TREE_DEPTH {
            return Err(LoomError::Wire(format!(
                "directory nesting exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
            )));
        }
        let mut symlinks = Vec::new();
        let mut child_dirs = Vec::new();

        let mut raw_entries: Vec<(String, PathBuf, fs::Metadata)> = Vec::new();
        for entry in fs::read_dir(abs_dir)? {
            let entry = entry?;
            let os_name = entry.file_name();
            let name = os_name.to_str().ok_or_else(|| LoomError::Projection {
                path: entry.path().display().to_string(),
                reason: "entry name is not valid UTF-8".to_owned(),
            })?;
            validate_tier_a_name(name)?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            raw_entries.push((name.to_owned(), path, meta));
        }
        raw_entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

        for (name, path, meta) in raw_entries {
            let ft = meta.file_type();
            if ft.is_dir() {
                child_dirs.push(name.clone());
                rel_dir.push(name);
                visit(&path, rel_dir, depth + 1, dirs, files, symlink_count)?;
                rel_dir.pop();
            } else if ft.is_file() {
                let executable = unix_executable_flag(&meta);
                files.push(DiscoveredFile {
                    abs_path: path,
                    rel_dir: rel_dir.clone(),
                    name,
                    executable,
                    size: meta.len(),
                });
            } else if ft.is_symlink() {
                let target_os = fs::read_link(&path)?;
                let target_str = target_os.to_str().ok_or_else(|| LoomError::Projection {
                    path: path.display().to_string(),
                    reason: "symlink target is not valid UTF-8".to_owned(),
                })?;
                validate_wire_symlink_target(target_str)?;
                symlinks.push((name, target_str.to_owned()));
                *symlink_count += 1;
            } else {
                return Err(LoomError::Projection {
                    path: path.display().to_string(),
                    reason: "unsupported special file kind (FIFO, socket, or device)".to_owned(),
                });
            }
        }

        dirs.insert(
            rel_dir.clone(),
            DiscoveredDir {
                rel_path: rel_dir.clone(),
                symlinks,
                child_dirs,
            },
        );
        Ok(())
    }

    visit(
        source_dir,
        &mut Vec::new(),
        0,
        &mut dirs,
        &mut files,
        &mut symlink_count,
    )?;

    // Parallel chunking & BLAKE3 hashing via rayon (bounded streaming, zero unsafe mmap).
    let chunked_results: Vec<Result<(&DiscoveredFile, crate::chunker::ChunkedFile)>> = files
        .par_iter()
        .map(|f| {
            let file = open_file_no_follow(&f.abs_path)?;
            let res = chunk_and_store_file(file, f.size, blob_store)?;
            Ok((f, res))
        })
        .collect();

    let mut files_by_dir: HashMap<Vec<String>, Vec<TreeEntry>> = HashMap::new();
    let mut maps_by_digest: BTreeMap<MapDigest, (ChunkMap, Vec<u8>)> = BTreeMap::new();
    let mut snapshot_maps_dedup: BTreeMap<FileDigest, MapDigest> = BTreeMap::new();
    let mut logical_bytes: u64 = 0;
    let mut new_chunk_bytes: u64 = 0;
    let mut reused_chunk_bytes: u64 = 0;

    for item in chunked_results {
        let (f, chunked) = item?;
        logical_bytes = logical_bytes.saturating_add(chunked.size);
        new_chunk_bytes = new_chunk_bytes.saturating_add(chunked.new_chunk_bytes);
        reused_chunk_bytes = reused_chunk_bytes.saturating_add(chunked.reused_chunk_bytes);
        if let Some(cmap) = chunked.chunk_map {
            let (md, bytes) = cmap.encode_with_digest()?;
            maps_by_digest.entry(md).or_insert((cmap, bytes));
            snapshot_maps_dedup.entry(chunked.file_digest).or_insert(md);
        }
        files_by_dir
            .entry(f.rel_dir.clone())
            .or_default()
            .push(TreeEntry {
                name: f.name.clone(),
                kind: TreeEntryKind::File {
                    executable: f.executable,
                    size: chunked.size,
                    file_digest: chunked.file_digest,
                },
            });
    }

    // Build canonical Merkle Tree bottom-up (deepest directories first).
    let mut dir_paths: Vec<Vec<String>> = dirs.keys().cloned().collect();
    dir_paths.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    let mut dir_digests: HashMap<Vec<String>, TreeDigest> = HashMap::new();
    let mut trees_by_digest: BTreeMap<TreeDigest, (Tree, Vec<u8>)> = BTreeMap::new();

    for rel_path in dir_paths {
        let disc = &dirs[&rel_path];
        let mut entries = files_by_dir.remove(&rel_path).unwrap_or_default();
        for (sname, target) in &disc.symlinks {
            entries.push(TreeEntry {
                name: sname.clone(),
                kind: TreeEntryKind::Symlink {
                    target: target.clone(),
                },
            });
        }
        for cname in &disc.child_dirs {
            let mut child_rel = disc.rel_path.clone();
            child_rel.push(cname.clone());
            let child_dig = dir_digests[&child_rel];
            entries.push(TreeEntry {
                name: cname.clone(),
                kind: TreeEntryKind::Directory {
                    tree_digest: child_dig,
                },
            });
        }
        let tree = Tree::new_canonical(entries)?;
        let (td, bytes) = tree.encode_with_digest()?;
        dir_digests.insert(rel_path, td);
        trees_by_digest.entry(td).or_insert((tree, bytes));
    }

    let root_tree_digest = dir_digests[&Vec::<String>::new()];

    // Validate in-tree symlink chains & cycles before committing!
    validate_tree_symlinks(root_tree_digest, |td| {
        trees_by_digest
            .get(&td)
            .map(|(t, _)| t.clone())
            .ok_or_else(|| LoomError::NotFound(td.to_canonical()))
    })?;

    Ok(BuiltIngest {
        root_tree_digest,
        trees: trees_by_digest
            .into_iter()
            .map(|(d, (t, b))| (d, t, b))
            .collect(),
        maps: maps_by_digest
            .into_iter()
            .map(|(d, (m, b))| (d, m, b))
            .collect(),
        snapshot_maps: snapshot_maps_dedup.into_iter().collect(),
        files: files.len() as u64,
        directories: dirs.len() as u64,
        symlinks: symlink_count,
        logical_bytes,
        new_chunk_bytes,
        reused_chunk_bytes,
    })
}

pub fn checkout(
    paths: &StorePaths,
    raw_ref: &str,
    target_path: &Path,
    opts: CheckoutOptions,
) -> Result<CheckoutReport> {
    let started = Instant::now();
    let parsed = parse_ref(raw_ref)?;

    // Startup recovery discipline (RFC 0002 §4 & RFC 0003 §1):
    // Acquire LOCK_SH first; inspect `journal/` non-mutatingly; escalate to LOCK_EX ONLY if a
    // pending `.loom-journal` exists (never in-place upgrade!). On read-only stores, emit a
    // non-mutating stderr warning and continue read-only.
    let mut shared_lock = paths.acquire_shared()?;
    if !list_journal_files(&paths.journal_dir)?.is_empty() {
        drop(shared_lock);
        match paths.acquire_exclusive() {
            Ok(excl) => {
                run_startup_recovery_if_needed(paths, &excl)?;
                drop(excl);
            }
            Err(LoomError::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                crate::diag::emit_warning(crate::diag::LoomWarning::ReadOnlyStoreSkippedRecovery);
            }
            Err(e) => return Err(e),
        }
        shared_lock = paths.acquire_shared()?;
    }

    let (shared_lock, cat, blob_store, snapshot_id, root_digest) =
        resolve_checkout_ref_with_autofetch(paths, shared_lock, &parsed, &opts)?;
    let _keep_shared_lock = shared_lock;

    // Subtree resolution: walks ONLY along `parsed.subpath`, never decoding untouched siblings!
    let resolved_entry = resolve_subpath(&cat, root_digest, &parsed.subpath)?;

    let mut report = CheckoutReport::new(root_digest, snapshot_id.clone());

    match resolved_entry {
        ResolvedSubpath::Symlink { .. } => {
            return Err(LoomError::BareSymlinkCheckout {
                path: raw_ref.to_owned(),
            });
        }
        ResolvedSubpath::File {
            name,
            executable,
            size,
            file_digest,
        } => {
            // Single-file checkout: refuse if target already exists (including empty directory).
            if fs::symlink_metadata(target_path).is_ok() {
                return Err(LoomError::TargetExists {
                    path: target_path.to_path_buf(),
                });
            }
            let parent = parent_or_dot(target_path);
            fs::create_dir_all(parent)?;
            let tmp = tempfile::Builder::new()
                .prefix(".loom-file-")
                .tempfile_in(parent)?;
            let tmp_path = tmp.into_temp_path();
            let stage_file_path = tmp_path.to_path_buf();
            // Remove empty placeholder so try_clone_into can create_new cleanly.
            let _ = fs::remove_file(&stage_file_path);

            let res = materialize_single_file(
                &cat,
                &blob_store,
                snapshot_id.as_ref(),
                file_digest,
                size,
                executable,
                &stage_file_path,
                opts.verify,
                &mut report,
            );
            if let Err(e) = res {
                let _ = fs::remove_file(&stage_file_path);
                return Err(e);
            }
            if let Err(e) = fs::rename(&stage_file_path, target_path) {
                let _ = fs::remove_file(&stage_file_path);
                return Err(LoomError::Projection {
                    path: name,
                    reason: format!("failed to publish single file: {e}"),
                });
            }
        }
        ResolvedSubpath::Directory(dir_digest) => {
            // Validate target: either absent OR pre-existing empty non-mount directory.
            let pre_existing_empty_dir = check_checkout_dir_target(target_path)?;
            let parent = parent_or_dot(target_path);
            fs::create_dir_all(parent)?;

            let stage_tmp = tempfile::Builder::new()
                .prefix(".loom-checkout-")
                .tempdir_in(parent)?;
            let stage_root = stage_tmp.path().to_path_buf();

            materialize_tree_into_dir(
                &cat,
                &blob_store,
                snapshot_id.as_ref(),
                dir_digest,
                &stage_root,
                opts.verify,
                &mut report,
            )?;

            if pre_existing_empty_dir {
                fs::remove_dir(target_path)?;
            }
            let persisted = stage_tmp.keep();
            if let Err(e) = fs::rename(&persisted, target_path) {
                let _ = fs::remove_dir_all(&persisted);
                return Err(LoomError::Io(e));
            }
        }
    }

    if let Some(ref sid) = snapshot_id {
        cat.record_advisory_usage(sid);
    }

    report.elapsed_ms = started.elapsed().as_millis();
    Ok(report)
}

#[derive(Debug)]
enum ResolvedSubpath {
    Directory(TreeDigest),
    File {
        name: String,
        executable: bool,
        size: u64,
        file_digest: FileDigest,
    },
    Symlink {
        #[allow(dead_code)]
        target: String,
    },
}

fn open_catalog_for_read(paths: &StorePaths) -> Result<Catalog> {
    match Catalog::open_writable(&paths.catalog_path) {
        Ok(c) => Ok(c),
        Err(e @ LoomError::StoreSchemaTooNew { .. }) => Err(e),
        Err(_) => match Catalog::open_readonly_consistent(&paths.catalog_path)? {
            Some(c) => Ok(c),
            None => Err(LoomError::StoreIncomplete {
                root: paths.root.clone(),
                reason: "missing `catalog.sqlite`".to_owned(),
            }),
        },
    }
}

/// Resolve `<ref>` across Tier 1 pins, snapshot/tree digests, and project `loom.lock` artifacts
/// with fail-closed pin-vs-lock disambiguation and safe `LOCK_SH -> release -> LOCK_EX -> fetch ->
/// release -> LOCK_SH -> re-verify` auto-fetching on cache miss (RFC 0002 §4 & RFC 0004 §7).
fn resolve_checkout_ref_with_autofetch(
    paths: &StorePaths,
    mut shared_lock: crate::catalog::SharedLock,
    parsed: &ParsedRef,
    opts: &CheckoutOptions,
) -> Result<(
    crate::catalog::SharedLock,
    Catalog,
    LooseBlobStore,
    Option<SnapshotId>,
    TreeDigest,
)> {
    let cat = open_catalog_for_read(paths)?;
    let blob_store = LooseBlobStore::open_readonly(paths.chunks_dir.clone(), paths.tmp_dir.clone());

    // Determine whether we should resolve via `loom.toml` + `loom.lock`.
    let lock_resolution_name: Option<String> = match &parsed.target {
        RefTarget::Lock(name) => Some(name.clone()),
        RefTarget::Unprefixed(name) if opts.manifest_path.is_some() => Some(name.clone()),
        _ => None,
    };

    if let Some(artifact_name) = lock_resolution_name {
        let manifest_path = LoomManifest::resolve_manifest_path(opts.manifest_path.as_deref())?;
        let manifest = LoomManifest::load(&manifest_path, opts.limits.allow_http_for_tests)?;
        let lockfile = load_and_verify_lockfile(&manifest, Some(&artifact_name), opts.frozen)?;
        let recipe = manifest
            .artifacts
            .get(&artifact_name)
            .ok_or_else(|| LoomError::NotFound(format!("lock:{artifact_name}")))?;
        let locked = lockfile
            .find(&artifact_name)
            .ok_or_else(|| LoomError::LockfileDrift {
                path: manifest.lock_path.clone(),
                reason: format!("artifact `{artifact_name}` missing from `loom.lock`"),
            })?;
        let td = TreeDigest::parse_canonical(&locked.output.tree_digest)?;
        let rd_bytes = parse_recipe_digest_bytes(&locked.recipe_digest)?;

        if let Some(snap) = find_complete_cached_snapshot(&cat, &blob_store, td)? {
            cat.upsert_lockfile_root_durable(
                &manifest.lock_path,
                &artifact_name,
                &snap.snapshot_id,
                td,
                &rd_bytes,
            )?;
            return Ok((shared_lock, cat, blob_store, Some(snap.snapshot_id), td));
        }

        if opts.offline {
            return Err(LoomError::OfflineMiss {
                name: artifact_name,
            });
        }

        // Safe lock transition: release LOCK_SH -> acquire LOCK_EX -> fetch -> release -> LOCK_SH!
        drop(cat);
        drop(shared_lock);
        let excl = paths.acquire_exclusive()?;
        run_startup_recovery_if_needed(paths, &excl)?;
        let mut cat_w = Catalog::open_writable(&paths.catalog_path)?;
        let blob_w = LooseBlobStore::new(paths.chunks_dir.clone(), paths.tmp_dir.clone())?;
        let fetched = fetch_one_locked_under_excl(
            paths,
            &mut cat_w,
            &blob_w,
            &manifest,
            recipe,
            locked,
            &opts.limits,
        )?;
        opportunistic_auto_gc_locked(paths, &mut cat_w, &blob_w, Some(fetched.snapshot_id.clone()))?;
        drop(cat_w);
        drop(excl);

        shared_lock = paths.acquire_shared()?;
        let cat_r = open_catalog_for_read(paths)?;
        // Re-verify resolved snapshot exists after re-acquiring LOCK_SH (RFC 0002 §4).
        let snap = cat_r
            .get_snapshot(&fetched.snapshot_id)?
            .ok_or_else(|| LoomError::NotFound(fetched.snapshot_id.to_string()))?;
        return Ok((
            shared_lock,
            cat_r,
            blob_store,
            Some(snap.snapshot_id),
            snap.root_tree_digest,
        ));
    }

    // Bare `<ref>` without `--manifest`: check BOTH local Tier 1 pin AND enclosing project's
    // `loom.toml` (walking up to `.git`) so pin-vs-`loom.lock` collisions fail closed (RFC 0004 §7).
    if let RefTarget::Unprefixed(name) = &parsed.target {
        let cwd_manifest_path = std::env::current_dir()
            .ok()
            .and_then(|d| crate::recipe::discover_manifest_upward(&d));
        let pin_match = cat.get_active_pin_by_name(name)?;
        let pin_snap = match pin_match {
            Some(p) => Some(
                cat.get_snapshot(&p.snapshot_id)?
                    .ok_or_else(|| LoomError::NotFound(p.snapshot_id.to_string()))?,
            ),
            None => None,
        };

        let project_manifest = match cwd_manifest_path {
            Some(ref mp) if mp.exists() => {
                let m = LoomManifest::load(mp, opts.limits.allow_http_for_tests)?;
                if m.artifacts.contains_key(name) {
                    Some(m)
                } else {
                    None
                }
            }
            _ => None,
        };

        if let Some(manifest) = project_manifest {
            let lockfile = load_and_verify_lockfile(&manifest, Some(name), opts.frozen)?;
            let recipe = &manifest.artifacts[name];
            let locked = lockfile.find(name).ok_or_else(|| LoomError::LockfileDrift {
                path: manifest.lock_path.clone(),
                reason: format!("artifact `{name}` missing from `loom.lock`"),
            })?;
            let lock_td = TreeDigest::parse_canonical(&locked.output.tree_digest)?;
            let rd_bytes = parse_recipe_digest_bytes(&locked.recipe_digest)?;

            if let Some(ref ps) = pin_snap {
                if ps.root_tree_digest != lock_td {
                    return Err(LoomError::AmbiguousRef { name: name.clone() });
                }
                // Identical tree_digest: refresh lockfile_roots and use local snapshot.
                cat.upsert_lockfile_root_durable(
                    &manifest.lock_path,
                    name,
                    &ps.snapshot_id,
                    lock_td,
                    &rd_bytes,
                )?;
                return Ok((
                    shared_lock,
                    cat,
                    blob_store,
                    Some(ps.snapshot_id.clone()),
                    ps.root_tree_digest,
                ));
            }

            if let Some(snap) = find_complete_cached_snapshot(&cat, &blob_store, lock_td)? {
                cat.upsert_lockfile_root_durable(
                    &manifest.lock_path,
                    name,
                    &snap.snapshot_id,
                    lock_td,
                    &rd_bytes,
                )?;
                return Ok((shared_lock, cat, blob_store, Some(snap.snapshot_id), lock_td));
            }

            if opts.offline {
                return Err(LoomError::OfflineMiss { name: name.clone() });
            }

            drop(cat);
            drop(shared_lock);
            let excl = paths.acquire_exclusive()?;
            run_startup_recovery_if_needed(paths, &excl)?;
            let mut cat_w = Catalog::open_writable(&paths.catalog_path)?;
            let blob_w = LooseBlobStore::new(paths.chunks_dir.clone(), paths.tmp_dir.clone())?;
            let fetched = fetch_one_locked_under_excl(
                paths,
                &mut cat_w,
                &blob_w,
                &manifest,
                recipe,
                locked,
                &opts.limits,
            )?;
            opportunistic_auto_gc_locked(
                paths,
                &mut cat_w,
                &blob_w,
                Some(fetched.snapshot_id.clone()),
            )?;
            drop(cat_w);
            drop(excl);

            shared_lock = paths.acquire_shared()?;
            let cat_r = open_catalog_for_read(paths)?;
            let snap = cat_r
                .get_snapshot(&fetched.snapshot_id)?
                .ok_or_else(|| LoomError::NotFound(fetched.snapshot_id.to_string()))?;
            return Ok((
                shared_lock,
                cat_r,
                blob_store,
                Some(snap.snapshot_id),
                snap.root_tree_digest,
            ));
        }
    }

    let (snapshot_id, root_digest) = resolve_local_ref(&cat, parsed)?;
    Ok((shared_lock, cat, blob_store, snapshot_id, root_digest))
}

fn resolve_local_ref(cat: &Catalog, parsed: &ParsedRef) -> Result<(Option<SnapshotId>, TreeDigest)> {
    match &parsed.target {
        RefTarget::Pin(name) => {
            let pin = cat
                .get_active_pin_by_name(name)?
                .ok_or_else(|| LoomError::NotFound(format!("pin:{name}")))?;
            let snap = cat
                .get_snapshot(&pin.snapshot_id)?
                .ok_or_else(|| LoomError::NotFound(pin.snapshot_id.to_string()))?;
            Ok((Some(snap.snapshot_id), snap.root_tree_digest))
        }
        RefTarget::Lock(name) => Err(LoomError::NotFound(format!(
            "lock:{name} (no `loom.toml` / `loom.lock` found for this reference)"
        ))),
        RefTarget::Snapshot(sid) => {
            let snap = cat
                .get_snapshot(sid)?
                .ok_or_else(|| LoomError::NotFound(sid.to_string()))?;
            Ok((Some(snap.snapshot_id), snap.root_tree_digest))
        }
        RefTarget::DigestPrefix(hex_prefix) => {
            let matches = cat.find_trees_by_hex_prefix(hex_prefix)?;
            match matches.len() {
                0 => Err(LoomError::NotFound(format!("blake3:{hex_prefix}"))),
                1 => Ok((None, matches[0])),
                n => Err(LoomError::InvalidRef {
                    input: format!("blake3:{hex_prefix}"),
                    reason: format!("digest prefix is ambiguous ({n} matching Trees)"),
                }),
            }
        }
        RefTarget::Unprefixed(name) => {
            if let Some(pin) = cat.get_active_pin_by_name(name)? {
                let snap = cat
                    .get_snapshot(&pin.snapshot_id)?
                    .ok_or_else(|| LoomError::NotFound(pin.snapshot_id.to_string()))?;
                return Ok((Some(snap.snapshot_id), snap.root_tree_digest));
            }
            if name.len() >= 8 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
                let matches = cat.find_trees_by_hex_prefix(&name.to_ascii_lowercase())?;
                if matches.len() == 1 {
                    return Ok((None, matches[0]));
                }
                if matches.len() > 1 {
                    return Err(LoomError::InvalidRef {
                        input: name.clone(),
                        reason: format!(
                            "hex prefix is ambiguous ({} matching Trees)",
                            matches.len()
                        ),
                    });
                }
            }
            Err(LoomError::NotFound(name.clone()))
        }
    }
}

fn resolve_subpath(
    cat: &Catalog,
    root_digest: TreeDigest,
    subpath: &[String],
) -> Result<ResolvedSubpath> {
    if subpath.is_empty() {
        return Ok(ResolvedSubpath::Directory(root_digest));
    }
    let mut current = root_digest;
    for (i, seg) in subpath.iter().enumerate() {
        let tree = cat
            .get_tree(current)?
            .ok_or_else(|| LoomError::NotFound(current.to_canonical()))?;
        let entry = tree
            .find_entry(seg)
            .ok_or_else(|| LoomError::NotFound(format!("subpath `{}`", subpath.join("/"))))?;
        if i + 1 < subpath.len() {
            match &entry.kind {
                TreeEntryKind::Directory { tree_digest } => current = *tree_digest,
                _ => {
                    return Err(LoomError::Projection {
                        path: subpath[..=i].join("/"),
                        reason: "intermediate subpath segment is not a directory".to_owned(),
                    });
                }
            }
        } else {
            return match &entry.kind {
                TreeEntryKind::Directory { tree_digest } => {
                    Ok(ResolvedSubpath::Directory(*tree_digest))
                }
                TreeEntryKind::File {
                    executable,
                    size,
                    file_digest,
                } => Ok(ResolvedSubpath::File {
                    name: entry.name.clone(),
                    executable: *executable,
                    size: *size,
                    file_digest: *file_digest,
                }),
                TreeEntryKind::Symlink { target } => Ok(ResolvedSubpath::Symlink {
                    target: target.clone(),
                }),
            };
        }
    }
    unreachable!()
}

fn check_checkout_dir_target(target_path: &Path) -> Result<bool> {
    match fs::symlink_metadata(target_path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(LoomError::Io(e)),
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                return Err(LoomError::TargetExists {
                    path: target_path.to_path_buf(),
                });
            }
            if fs::read_dir(target_path)?.next().is_some() {
                return Err(LoomError::TargetExists {
                    path: target_path.to_path_buf(),
                });
            }
            // Refuse to remove a mount point.
            #[cfg(unix)]
            if let Some(parent) = target_path.parent() {
                use std::os::unix::fs::MetadataExt;
                let parent_path = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
                if let Ok(pmeta) = fs::metadata(parent_path)
                    && pmeta.dev() != meta.dev()
                {
                    return Err(LoomError::Projection {
                        path: target_path.display().to_string(),
                        reason: "target directory is a mount point and cannot be replaced"
                            .to_owned(),
                    });
                }
            }
            Ok(true)
        }
    }
}

/// Materialize `dir_digest` into an already-created empty `stage_root` directory, validating
/// target-volume sensitivity and symlink-chain containment BEFORE writing any file!
pub(crate) fn materialize_tree_into_dir(
    cat: &Catalog,
    blob_store: &dyn BlobStore,
    snapshot_id: Option<&SnapshotId>,
    dir_digest: TreeDigest,
    stage_root: &Path,
    verify_clones: bool,
    report: &mut CheckoutReport,
) -> Result<()> {
    // 1. Load projected subtree into memory and validate symlink chains + target-volume collisions.
    let mut tree_cache: HashMap<TreeDigest, Tree> = HashMap::new();
    let sensitivity = probe_volume_sensitivity(stage_root)?;

    fn preflight_tree(
        cat: &Catalog,
        digest: TreeDigest,
        rel_dir: &mut Vec<String>,
        depth: usize,
        sensitivity: crate::fs_meta::VolumeSensitivity,
        cache: &mut HashMap<TreeDigest, Tree>,
    ) -> Result<()> {
        if depth > MAX_TREE_DEPTH {
            return Err(LoomError::Wire(format!(
                "Tree depth exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
            )));
        }
        let tree = if let Some(t) = cache.get(&digest) {
            t.clone()
        } else {
            let t = cat
                .get_tree(digest)?
                .ok_or_else(|| LoomError::NotFound(digest.to_canonical()))?;
            cache.insert(digest, t.clone());
            t
        };

        let port = check_directory_portability(&tree.entries);
        if sensitivity.case_insensitive && !port.case_collisions.is_empty() {
            let (a, b) = &port.case_collisions[0];
            return Err(LoomError::Projection {
                path: rel_dir.join("/"),
                reason: format!("case-insensitive target volume collision between `{a}` and `{b}`"),
            });
        }
        if sensitivity.unicode_norm_insensitive && !port.unicode_norm_collisions.is_empty() {
            let (a, b) = &port.unicode_norm_collisions[0];
            return Err(LoomError::Projection {
                path: rel_dir.join("/"),
                reason: format!(
                    "Unicode normalization collision on target volume between `{a}` and `{b}`"
                ),
            });
        }
        if sensitivity.case_insensitive
            && sensitivity.unicode_norm_insensitive
            && !port.case_and_norm_collisions.is_empty()
        {
            let (a, b) = &port.case_and_norm_collisions[0];
            return Err(LoomError::Projection {
                path: rel_dir.join("/"),
                reason: format!(
                    "combined case + Unicode normalization collision on target volume between `{a}` and `{b}`"
                ),
            });
        }
        #[cfg(windows)]
        if !port.windows_incompatible.is_empty() {
            return Err(LoomError::Projection {
                path: rel_dir.join("/"),
                reason: format!(
                    "Windows-incompatible entry name `{}`",
                    port.windows_incompatible[0]
                ),
            });
        }

        for entry in &tree.entries {
            if let TreeEntryKind::Directory { tree_digest } = &entry.kind {
                rel_dir.push(entry.name.clone());
                preflight_tree(cat, *tree_digest, rel_dir, depth + 1, sensitivity, cache)?;
                rel_dir.pop();
            }
        }
        Ok(())
    }

    preflight_tree(
        cat,
        dir_digest,
        &mut Vec::new(),
        0,
        sensitivity,
        &mut tree_cache,
    )?;

    validate_tree_symlinks(dir_digest, |d| {
        tree_cache
            .get(&d)
            .cloned()
            .ok_or_else(|| LoomError::NotFound(d.to_canonical()))
    })?;

    // 2. Materialize recursively into `stage_root`.
    #[allow(clippy::too_many_arguments)]
    fn write_dir(
        cat: &Catalog,
        blob_store: &dyn BlobStore,
        snapshot_id: Option<&SnapshotId>,
        root_digest: TreeDigest,
        current_digest: TreeDigest,
        rel_dir: &mut Vec<String>,
        abs_dir: &Path,
        tree_cache: &mut HashMap<TreeDigest, Tree>,
        verify_clones: bool,
        report: &mut CheckoutReport,
    ) -> Result<()> {
        report.directories += 1;
        let tree = tree_cache[&current_digest].clone();
        for entry in &tree.entries {
            let dest = abs_dir.join(&entry.name);
            match &entry.kind {
                TreeEntryKind::Directory { tree_digest } => {
                    fs::create_dir(&dest)?;
                    rel_dir.push(entry.name.clone());
                    write_dir(
                        cat,
                        blob_store,
                        snapshot_id,
                        root_digest,
                        *tree_digest,
                        rel_dir,
                        &dest,
                        tree_cache,
                        verify_clones,
                        report,
                    )?;
                    rel_dir.pop();
                }
                TreeEntryKind::File {
                    executable,
                    size,
                    file_digest,
                } => {
                    materialize_single_file(
                        cat,
                        blob_store,
                        snapshot_id,
                        *file_digest,
                        *size,
                        *executable,
                        &dest,
                        verify_clones,
                        report,
                    )?;
                }
                TreeEntryKind::Symlink { target } => {
                    let mut link_path = rel_dir.clone();
                    link_path.push(entry.name.clone());
                    let resolved = resolve_symlink_in_tree(
                        root_digest,
                        rel_dir,
                        &link_path,
                        target,
                        tree_cache,
                        &mut |d| {
                            cat.get_tree(d)?
                                .ok_or_else(|| LoomError::NotFound(d.to_canonical()))
                        },
                    )?;
                    create_platform_symlink(target, &dest, resolved)?;
                    report.symlinks += 1;
                }
            }
        }
        Ok(())
    }

    write_dir(
        cat,
        blob_store,
        snapshot_id,
        dir_digest,
        dir_digest,
        &mut Vec::new(),
        stage_root,
        &mut tree_cache,
        verify_clones,
        report,
    )
}

#[allow(clippy::too_many_arguments)]
fn materialize_single_file(
    cat: &Catalog,
    blob_store: &dyn BlobStore,
    snapshot_id: Option<&SnapshotId>,
    file_digest: FileDigest,
    size: u64,
    executable: bool,
    dest: &Path,
    verify_clones: bool,
    report: &mut CheckoutReport,
) -> Result<()> {
    if size == 0 {
        if file_digest != FileDigest::EMPTY {
            return Err(LoomError::DigestMismatch {
                kind: "empty file",
                expected: FileDigest::EMPTY.to_canonical(),
                actual: file_digest.to_canonical(),
            });
        }
        File::create_new(dest)?;
        apply_checkout_mode(dest, executable)?;
        report.empty_files += 1;
        return Ok(());
    }

    let map_digest = match snapshot_id {
        Some(sid) => cat.lookup_snapshot_map(sid, file_digest)?,
        None => cat.lookup_chunk_map_any_profile(file_digest)?,
    }
    .ok_or_else(|| {
        LoomError::NotFound(format!("ChunkMap for file {}", file_digest.to_canonical()))
    })?;

    let map = cat
        .get_chunk_map(map_digest)?
        .ok_or_else(|| LoomError::NotFound(map_digest.to_canonical()))?;

    if map.file_digest != file_digest || map.size != size {
        return Err(LoomError::Wire(format!(
            "ChunkMap {} disagrees with Tree entry for {}",
            map_digest, file_digest
        )));
    }

    // Single-chunk fast path: attempt CoW reflink directly from BlobStore!
    if map.chunks.len() == 1 {
        let cdig = map.chunks[0].chunk_digest;
        match blob_store.try_clone_into(cdig, dest)? {
            CloneOutcome::Cloned => {
                apply_checkout_mode(dest, executable)?;
                if verify_clones {
                    let actual = hash_file_streaming(dest)?;
                    if actual != file_digest {
                        return Err(LoomError::DigestMismatch {
                            kind: "cloned file",
                            expected: file_digest.to_canonical(),
                            actual: actual.to_canonical(),
                        });
                    }
                }
                report.cloned_files += 1;
                report.cloned_bytes += size;
                return Ok(());
            }
            CloneOutcome::Unsupported => {
                // Fall through to verified copy below.
                stream_chunks_to_file(blob_store, &map, dest, executable)?;
                report.copied_files += 1;
                report.copied_bytes += size;
                return Ok(());
            }
        }
    }

    // Multi-chunk path: stream-assemble directly into `dest`, verifying per-chunk + whole-file digests.
    stream_chunks_to_file(blob_store, &map, dest, executable)?;
    report.assembled_files += 1;
    report.assembled_bytes += size;
    Ok(())
}

fn stream_chunks_to_file(
    blob_store: &dyn BlobStore,
    map: &ChunkMap,
    dest: &Path,
    executable: bool,
) -> Result<()> {
    let mut out = File::create_new(dest)?;
    let mut whole_hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total_written: u64 = 0;

    for chunk in &map.chunks {
        let mut reader = blob_store.open_read(chunk.chunk_digest)?;
        let mut chunk_hasher = blake3::Hasher::new();
        let mut chunk_read: u64 = 0;
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    chunk_hasher.update(&buf[..n]);
                    whole_hasher.update(&buf[..n]);
                    out.write_all(&buf[..n])?;
                    chunk_read += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    let actual = ChunkDigest(*chunk_hasher.finalize().as_bytes());
                    return Err(LoomError::DigestMismatch {
                        kind: "chunk",
                        expected: chunk.chunk_digest.to_canonical(),
                        actual: actual.to_canonical(),
                    });
                }
                Err(e) => return Err(LoomError::Io(e)),
            }
        }
        if chunk_read != u64::from(chunk.length) {
            return Err(LoomError::Wire(format!(
                "chunk {} length mismatch: expected {}, got {chunk_read}",
                chunk.chunk_digest, chunk.length
            )));
        }
        total_written += chunk_read;
    }

    let actual = FileDigest(*whole_hasher.finalize().as_bytes());
    if actual != map.file_digest {
        return Err(LoomError::DigestMismatch {
            kind: "reassembled file",
            expected: map.file_digest.to_canonical(),
            actual: actual.to_canonical(),
        });
    }
    if total_written != map.size {
        return Err(LoomError::Wire(format!(
            "reassembled size mismatch: expected {}, got {total_written}",
            map.size
        )));
    }
    drop(out);
    apply_checkout_mode(dest, executable)?;
    Ok(())
}

pub fn hash_file_streaming(path: &Path) -> Result<FileDigest> {
    let mut f = open_file_no_follow(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(FileDigest(*hasher.finalize().as_bytes()))
}

pub fn pin_artifact(
    paths: &StorePaths,
    raw_ref: &str,
    name: Option<&str>,
) -> Result<(SnapshotId, Option<String>)> {
    pin_artifact_with_reason(paths, raw_ref, name, None)
}

pub fn pin_artifact_with_reason(
    paths: &StorePaths,
    raw_ref: &str,
    name: Option<&str>,
    reason: Option<&str>,
) -> Result<(SnapshotId, Option<String>)> {
    if let Some(tag) = name {
        validate_identifier(tag)?;
    }
    let normalized_reason = match reason {
        Some(r) => Some(crate::meta::validate_pin_reason(r)?),
        None => None,
    };
    let parsed = parse_ref(raw_ref)?;
    if !parsed.subpath.is_empty() {
        return Err(LoomError::InvalidRef {
            input: raw_ref.to_owned(),
            reason: "cannot pin a subpath; pin the root snapshot instead".to_owned(),
        });
    }

    let lock = paths.acquire_exclusive()?;
    run_startup_recovery_if_needed(paths, &lock)?;
    let mut cat = Catalog::open_writable(&paths.catalog_path)?;

    if let Some(tag) = name
        && cat.pin_name_is_taken(tag)?
    {
        return Err(LoomError::PinAlreadyExists {
            name: tag.to_owned(),
        });
    }

    let (maybe_sid, tree_dig) = match &parsed.target {
        RefTarget::Lock(artifact_name) => {
            let mp = LoomManifest::resolve_manifest_path(None)?;
            let manifest = LoomManifest::load(&mp, false)?;
            let lockfile = load_and_verify_lockfile(&manifest, Some(artifact_name), false)?;
            let locked = lockfile
                .find(artifact_name)
                .ok_or_else(|| LoomError::NotFound(format!("lock:{artifact_name}")))?;
            let td = TreeDigest::parse_canonical(&locked.output.tree_digest)?;
            (None, td)
        }
        RefTarget::Unprefixed(artifact_name) => match resolve_local_ref(&cat, &parsed) {
            Ok(res) => res,
            Err(LoomError::NotFound(_)) => {
                // Also allow pinning an already-fetched `loom.lock` artifact by name!
                let mp = std::env::current_dir()
                    .ok()
                    .and_then(|d| crate::recipe::discover_manifest_upward(&d));
                if let Some(mp) = mp
                    && let Ok(manifest) = LoomManifest::load(&mp, false)
                    && manifest.artifacts.contains_key(artifact_name)
                {
                    let lockfile = load_and_verify_lockfile(&manifest, Some(artifact_name), false)?;
                    let locked = lockfile
                        .find(artifact_name)
                        .ok_or_else(|| LoomError::NotFound(artifact_name.clone()))?;
                    let td = TreeDigest::parse_canonical(&locked.output.tree_digest)?;
                    (None, td)
                } else {
                    return Err(LoomError::NotFound(artifact_name.clone()));
                }
            }
            Err(e) => return Err(e),
        },
        _ => resolve_local_ref(&cat, &parsed)?,
    };
    let blob_store_ro =
        LooseBlobStore::open_readonly(paths.chunks_dir.clone(), paths.tmp_dir.clone());
    let snapshot_id = match maybe_sid {
        Some(sid) => sid,
        None => find_complete_cached_snapshot(&cat, &blob_store_ro, tree_dig)?
            .ok_or_else(|| LoomError::NotFound(tree_dig.to_canonical()))?
            .snapshot_id,
    };

    let now = unix_now();
    let new_pin = MetaPin {
        name: name.map(str::to_owned),
        state: PinState::Active,
        op_uuid: None,
        pinned_at: now,
        reason: normalized_reason.clone(),
    };

    // Build full updated pin set and write `.meta` atomically FIRST!
    let mut all_pins: Vec<MetaPin> = cat
        .list_pins_for_snapshot(&snapshot_id)?
        .into_iter()
        .map(|p| MetaPin {
            name: p.name,
            state: p.state,
            op_uuid: p.op_uuid,
            pinned_at: p.pinned_at,
            reason: p.reason,
        })
        .collect();
    all_pins.push(new_pin.clone());

    let next_gen = current_meta_generation(&paths.snapshots_dir, &snapshot_id) + 1;
    let export = cat.build_meta_export(&snapshot_id, next_gen, Some(all_pins))?;
    write_meta_atomic(&paths.tmp_dir, &paths.snapshots_dir, &export)?;

    // Commit SQLite LAST.
    cat.conn_mut()
        .execute(
            "INSERT INTO pins (snapshot_id, name, state, op_uuid, pinned_at, reason) VALUES (?1, ?2, 'active', NULL, ?3, ?4)",
            params![snapshot_id.as_str(), name, now, normalized_reason.as_deref()],
        )
        .map_err(|e| LoomError::Catalog(e.to_string()))?;

    Ok((snapshot_id, name.map(str::to_owned)))
}

pub fn unpin_artifact(paths: &StorePaths, target: &str) -> Result<usize> {
    let lock = paths.acquire_exclusive()?;
    run_startup_recovery_if_needed(paths, &lock)?;
    let mut cat = Catalog::open_writable(&paths.catalog_path)?;

    if target.starts_with("snap_") {
        let sid = SnapshotId::parse(target)?;
        let existing = cat.list_pins_for_snapshot(&sid)?;
        let active_count = existing.iter().filter(|p| p.state == PinState::Active).count();
        if active_count == 0 {
            return Err(LoomError::NotFound(format!("active pin for {sid}")));
        }
        let remaining_reserved: Vec<MetaPin> = existing
            .into_iter()
            .filter(|p| p.state == PinState::Reserved)
            .map(|p| MetaPin {
                name: p.name,
                state: p.state,
                op_uuid: p.op_uuid,
                pinned_at: p.pinned_at,
                reason: p.reason,
            })
            .collect();

        if remaining_reserved.is_empty() {
            // Last pin(s) removed: delete SQLite pins first, then unlink `.meta`.
            cat.conn_mut()
                .execute(
                    "DELETE FROM pins WHERE snapshot_id = ?1 AND state = 'active'",
                    params![sid.as_str()],
                )
                .map_err(|e| LoomError::Catalog(e.to_string()))?;
            remove_meta_file(&paths.snapshots_dir, &sid)?;
        } else {
            let next_gen = current_meta_generation(&paths.snapshots_dir, &sid) + 1;
            let export = cat.build_meta_export(&sid, next_gen, Some(remaining_reserved))?;
            write_meta_atomic(&paths.tmp_dir, &paths.snapshots_dir, &export)?;
            cat.conn_mut()
                .execute(
                    "DELETE FROM pins WHERE snapshot_id = ?1 AND state = 'active'",
                    params![sid.as_str()],
                )
                .map_err(|e| LoomError::Catalog(e.to_string()))?;
        }
        return Ok(active_count);
    }

    // Unpin by pin name.
    let pin = cat
        .get_active_pin_by_name(target)?
        .ok_or_else(|| LoomError::NotFound(format!("pin `{target}`")))?;
    let all_pins = cat.list_pins_for_snapshot(&pin.snapshot_id)?;
    let remaining: Vec<MetaPin> = all_pins
        .into_iter()
        .filter(|p| p.pin_id != pin.pin_id)
        .map(|p| MetaPin {
            name: p.name,
            state: p.state,
            op_uuid: p.op_uuid,
            pinned_at: p.pinned_at,
            reason: p.reason,
        })
        .collect();

    if remaining.is_empty() {
        // Last pin removed: delete SQLite row first, then unlink `.meta`.
        cat.conn_mut()
            .execute("DELETE FROM pins WHERE pin_id = ?1", params![pin.pin_id])
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        remove_meta_file(&paths.snapshots_dir, &pin.snapshot_id)?;
    } else {
        // Other pins remain: rewrite `.meta` FIRST so unpinned tag never resurrects on rebuild!
        let next_gen = current_meta_generation(&paths.snapshots_dir, &pin.snapshot_id) + 1;
        let export = cat.build_meta_export(&pin.snapshot_id, next_gen, Some(remaining))?;
        write_meta_atomic(&paths.tmp_dir, &paths.snapshots_dir, &export)?;
        cat.conn_mut()
            .execute("DELETE FROM pins WHERE pin_id = ?1", params![pin.pin_id])
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
    }
    Ok(1)
}

pub fn verify_store(paths: &StorePaths) -> Result<VerifyReport> {
    match crate::catalog::open_store_readonly(paths)? {
        crate::catalog::StoreOpenState::Absent => Err(LoomError::NotFound(format!(
            "no Loom store found at `{}`",
            paths.root.display()
        ))),
        crate::catalog::StoreOpenState::Ready(ro) => verify_catalog_locked(paths, &ro.catalog),
        other => Err(other.into_error(paths).unwrap()),
    }
}

pub(crate) fn verify_catalog_locked(paths: &StorePaths, cat: &Catalog) -> Result<VerifyReport> {
    let blob_store = LooseBlobStore::open_readonly(paths.chunks_dir.clone(), paths.tmp_dir.clone());
    let mut report = VerifyReport::default();

    // 1. Verify all catalog objects decode canonically, match BLAKE3 digest, and collect
    //    every referenced chunk digest from ChunkMaps to guarantee none are missing on disk!
    let mut expected_chunks: HashSet<ChunkDigest> = HashSet::new();
    let mut expected_tree_edges: usize = 0;
    let mut expected_map_chunks: usize = 0;
    let mut stmt = cat
        .conn()
        .prepare("SELECT kind, digest, bytes FROM objects")
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, u8>(0)?,
                r.get::<_, Vec<u8>>(1)?,
                r.get::<_, Vec<u8>>(2)?,
            ))
        })
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
    for row in rows {
        let (kind, dig_vec, bytes) = row.map_err(|e| LoomError::Catalog(e.to_string()))?;
        let expected: [u8; 32] = dig_vec.try_into().map_err(|bad: Vec<u8>| {
            LoomError::CatalogIntegrity(format!("corrupt object digest len {}", bad.len()))
        })?;
        let actual = *blake3::hash(&bytes).as_bytes();
        if actual != expected {
            return Err(LoomError::DigestMismatch {
                kind: "catalog object",
                expected: crate::wire::encode_hex(&expected),
                actual: crate::wire::encode_hex(&actual),
            });
        }
        match kind {
            KIND_TREE => {
                let tree = Tree::decode(&bytes)?;
                expected_tree_edges += tree.entries.len();
            }
            KIND_CHUNK_MAP => {
                let map = ChunkMap::decode(&bytes)?;
                expected_map_chunks += map.chunks.len();
                for c in &map.chunks {
                    expected_chunks.insert(c.chunk_digest);
                }
            }
            other => {
                return Err(LoomError::Wire(format!("unknown object kind {other}")));
            }
        }
        report.objects_checked += 1;
    }

    // Verify index row counts match decoded canonical objects (RFC 0002 §5).
    let actual_tree_edges: i64 = cat
        .conn()
        .query_row("SELECT COUNT(*) FROM tree_edges", [], |r| r.get(0))
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
    if actual_tree_edges as usize != expected_tree_edges {
        return Err(LoomError::CatalogIntegrity(format!(
            "tree_edges index mismatch: expected {expected_tree_edges} rows, found {actual_tree_edges}"
        )));
    }
    report.tree_edges_checked = expected_tree_edges;
    let actual_map_chunks: i64 = cat
        .conn()
        .query_row("SELECT COUNT(*) FROM map_chunks", [], |r| r.get(0))
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
    if actual_map_chunks as usize != expected_map_chunks {
        return Err(LoomError::CatalogIntegrity(format!(
            "map_chunks index mismatch: expected {expected_map_chunks} rows, found {actual_map_chunks}"
        )));
    }
    report.map_chunks_checked = expected_map_chunks;

    // 2. Verify all referenced chunks exist AND all chunks on disk pass BLAKE3 verification.
    let disk_chunks: HashSet<ChunkDigest> = blob_store.list_all()?.into_iter().collect();
    for needed in &expected_chunks {
        if !disk_chunks.contains(needed) {
            return Err(LoomError::BlobNotFound(needed.to_canonical()));
        }
    }
    let mut buf = [0u8; 64 * 1024];
    for cdig in &disk_chunks {
        let mut r = blob_store.open_read(*cdig)?;
        loop {
            match r.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    return Err(LoomError::DigestMismatch {
                        kind: "chunk blob",
                        expected: cdig.to_canonical(),
                        actual: e.to_string(),
                    });
                }
                Err(e) => return Err(LoomError::Io(e)),
            }
        }
        report.chunks_checked += 1;
    }

    // 3. Verify all `.meta` exports (checksum, embedded objects, and referenced chunks).
    if paths.snapshots_dir.exists() {
        for entry in fs::read_dir(&paths.snapshots_dir)? {
            let entry = entry?;
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("meta") {
                let export = read_meta_file(&p)?;
                for obj in &export.objects {
                    if obj.kind == KIND_CHUNK_MAP {
                        let m = ChunkMap::decode(&obj.bytes)?;
                        for c in &m.chunks {
                            if !disk_chunks.contains(&c.chunk_digest) {
                                return Err(LoomError::BlobNotFound(
                                    c.chunk_digest.to_canonical(),
                                ));
                            }
                        }
                    }
                }
                report.meta_files_checked += 1;
            }
        }
    }

    Ok(report)
}

/// Convenience GC entrypoint that prunes all unpinned Tier 3 snapshots (delegating to RFC 0004's
/// unified three-tier GC engine with `prune_cache: true`).
pub fn gc_store(paths: &StorePaths, dry_run: bool) -> Result<GcReport> {
    let ext = gc_three_tier(
        paths,
        GcOptions {
            dry_run,
            prune_cache: true,
            ..Default::default()
        },
    )?;
    Ok(ext.base)
}

fn parent_or_dot(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

pub(crate) fn current_meta_generation(snapshots_dir: &Path, snapshot_id: &SnapshotId) -> u64 {
    let p = snapshots_dir.join(format!("{snapshot_id}.meta"));
    read_meta_file(&p).map(|m| m.generation).unwrap_or(0)
}

pub(crate) fn unix_executable_flag(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        crate::wire::mode_is_executable(meta.mode())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

pub(crate) fn apply_checkout_mode(path: &Path, executable: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let umask = crate::fs_meta::current_umask();
        let base = if executable { 0o777 } else { 0o666 };
        let mode = base & !umask;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = executable;
        // On Windows ReFS, `reflink_copy::reflink` can preserve `FILE_ATTRIBUTE_READONLY`
        // from read-only store blobs; clear it so checked-out files are ordinary and writable.
        let mut perms = fs::metadata(path)?.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            fs::set_permissions(path, perms)?;
        }
        Ok(())
    }
}

pub(crate) fn create_platform_symlink(
    wire_target: &str,
    dest: &Path,
    resolved: ResolvedSymlinkTarget,
) -> Result<()> {
    #[cfg(unix)]
    {
        let _ = resolved;
        std::os::unix::fs::symlink(wire_target, dest)?;
        Ok(())
    }
    #[cfg(windows)]
    {
        // Translate canonical POSIX `/` separators to `\` and validate target segments.
        for seg in wire_target.split('/') {
            if seg != "." && seg != ".." && !seg.is_empty() && !crate::wire::is_windows_safe_name(seg) {
                return Err(LoomError::Projection {
                    path: dest.display().to_string(),
                    reason: format!("Windows-unsafe symlink target segment `{seg}`"),
                });
            }
        }
        let win_target = wire_target.replace('/', "\\");
        match resolved {
            ResolvedSymlinkTarget::Directory => {
                std::os::windows::fs::symlink_dir(&win_target, dest)?;
                Ok(())
            }
            ResolvedSymlinkTarget::File => {
                std::os::windows::fs::symlink_file(&win_target, dest)?;
                Ok(())
            }
            ResolvedSymlinkTarget::DanglingInsideRoot => Err(LoomError::Projection {
                path: dest.display().to_string(),
                reason: format!(
                    "cannot create untyped dangling symlink `{wire_target}` on Windows"
                ),
            }),
        }
    }
}

pub(crate) fn open_file_no_follow(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        File::open(path)
    }
}
