use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rusqlite::params;

use crate::acquire::{AcquisitionLimits, ExpectedSource, acquire_and_ingest_recipe};
use crate::blob::{BlobStore, LooseBlobStore};
use crate::catalog::{Catalog, SnapshotRow, StorePaths, unix_now};
use crate::error::{LoomError, Result};
use crate::fs_meta::sync_dir_barrier;
use crate::journal::{list_journal_files, read_journal_file};
use crate::meta::read_meta_file;
use crate::ops::GcReport;
use crate::recipe::{
    ArtifactRecipe, LockedArtifact, LockedOutput, LockedSource, LoomConfig, LoomLock,
    LoomManifest, RECIPE_SCHEMA_V1, RecipeSource, compute_tree_portability,
    enforce_declared_platforms,
};
use crate::sync::run_startup_recovery_if_needed;
use crate::wire::{ChunkDigest, KIND_CHUNK_MAP, KIND_TREE, SnapshotId, Tree, TreeDigest};

pub const GDSF_SIZE_FLOOR_BYTES: f64 = 64.0 * 1024.0; // 64 KiB floor

#[derive(Debug, Clone, Default)]
pub struct LockOptions {
    pub manifest_path: Option<PathBuf>,
    pub artifact: Option<String>,
    pub update: bool,
    pub limits: AcquisitionLimits,
}

#[derive(Debug, Clone)]
pub struct LockArtifactSummary {
    pub name: String,
    pub tree_digest: TreeDigest,
    pub snapshot_id: Option<SnapshotId>,
    pub preserved_from_existing_lock: bool,
    pub logical_bytes: u64,
    pub new_chunk_bytes: u64,
    pub reused_chunk_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct LockReport {
    pub lock_path: PathBuf,
    pub artifacts: Vec<LockArtifactSummary>,
    pub elapsed_ms: u128,
}

#[derive(Debug, Clone, Default)]
pub struct FetchOptions {
    pub manifest_path: Option<PathBuf>,
    pub artifact: Option<String>,
    pub frozen: bool,
    pub limits: AcquisitionLimits,
}

#[derive(Debug, Clone)]
pub struct FetchArtifactSummary {
    pub name: String,
    pub snapshot_id: SnapshotId,
    pub tree_digest: TreeDigest,
    pub cache_hit: bool,
    pub logical_bytes: u64,
    pub new_chunk_bytes: u64,
    pub reused_chunk_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct FetchReport {
    pub lock_path: PathBuf,
    pub artifacts: Vec<FetchArtifactSummary>,
    pub elapsed_ms: u128,
}

#[derive(Debug, Clone, Default)]
pub struct GcOptions {
    pub dry_run: bool,
    /// Optional explicit budget override (`None` reads `~/.loom/config.toml`, default `20 GiB`).
    pub cache_budget_override: Option<u64>,
    /// Optional physical high-water mark (used by opportunistic auto-GC: evict down to
    /// `cache_budget_override` ONLY if physical `evictable_bytes_before > high_water_trigger`).
    pub high_water_trigger: Option<u64>,
    /// Evict all Tier 3 snapshots down to 0 bytes while preserving Tier 1 pins & Tier 2 live lockfiles.
    pub prune_cache: bool,
    /// Snapshot created/touched by the currently running command (counted in `U`, excluded from eviction).
    pub protect_snapshot: Option<SnapshotId>,
}

#[derive(Debug, Clone)]
pub struct ExtendedGcReport {
    pub base: GcReport,
    pub tier1_roots: usize,
    pub tier2_live_lockfiles: usize,
    pub stale_lockfile_rows_pruned: usize,
    pub tier3_band_a_evicted: usize,
    pub tier3_band_b_evicted: usize,
    pub tier3_retained: usize,
    pub evictable_bytes_before: u64,
    pub evictable_bytes_after: u64,
    pub budget_bytes: u64,
    pub catalog_chunks_removed: usize,
    pub catalog_bytes_freed: u64,
    pub orphan_chunks_removed: usize,
    pub orphan_bytes_freed: u64,
    pub unreadable_journals: Vec<UnreadableJournalEntry>,
}

#[derive(Debug, Clone)]
pub struct StatusPinEntry {
    pub name: Option<String>,
    pub snapshot_id: SnapshotId,
    pub state: String,
    pub logical_bytes: u64,
    pub unique_reclaimable_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceLockState {
    Live,
    Unreadable { reason: String },
    Stale,
}

#[derive(Debug, Clone)]
pub struct StatusWorkspaceEntry {
    pub lockfile_path: PathBuf,
    pub live: bool,
    pub state: WorkspaceLockState,
    pub artifact_count: usize,
    pub logical_bytes: u64,
    pub unique_reclaimable_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct UnreadableJournalEntry {
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct StatusTier3Entry {
    pub snapshot_id: SnapshotId,
    pub origin: String,
    pub source_summary: Option<String>,
    pub logical_bytes: u64,
    pub unique_reclaimable_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct StoreStatusReport {
    pub store_root: PathBuf,
    pub store_initialized: bool,
    pub total_chunk_count: usize,
    pub total_physical_chunk_bytes: u64,
    pub tier1_protected_bytes: u64,
    pub tier2_protected_bytes: u64,
    pub tier3_evictable_bytes: u64,
    pub cache_budget_bytes: u64,
    pub tier1_pins: Vec<StatusPinEntry>,
    pub tier2_workspaces: Vec<StatusWorkspaceEntry>,
    pub tier3_cache: Vec<StatusTier3Entry>,
    pub unreadable_journals: Vec<UnreadableJournalEntry>,
}

// ============================================================================
// `loom lock` & `loom fetch`
// ============================================================================

pub fn lock_manifest(paths: &StorePaths, opts: LockOptions) -> Result<LockReport> {
    let started = Instant::now();
    let manifest_path = LoomManifest::resolve_manifest_path(opts.manifest_path.as_deref())?;
    let manifest = LoomManifest::load(&manifest_path, opts.limits.allow_http_for_tests)?;

    if let Some(ref only_name) = opts.artifact
        && !manifest.artifacts.contains_key(only_name)
    {
        return Err(LoomError::NotFound(format!(
            "artifact `{only_name}` in `{}`",
            manifest.manifest_path.display()
        )));
    }

    let existing_lock = if manifest.lock_path.exists() {
        Some(LoomLock::load(&manifest.lock_path)?)
    } else {
        None
    };

    let lock = paths.acquire_exclusive()?;
    run_startup_recovery_if_needed(paths, &lock)?;
    let mut cat = Catalog::open_writable(&paths.catalog_path)?;
    let blob_store = LooseBlobStore::new(paths.chunks_dir.clone(), paths.tmp_dir.clone())?;

    let mut next_locked: BTreeMap<String, LockedArtifact> = BTreeMap::new();
    // When `--artifact <name>` is passed, preserve all other existing locked artifacts verbatim (RFC 0004 §7).
    if opts.artifact.is_some()
        && let Some(ref ex) = existing_lock
    {
        for a in &ex.artifacts {
            next_locked.insert(a.name.clone(), a.clone());
        }
    }

    let mut summaries = Vec::new();
    let mut pending_lock_roots: Vec<(String, SnapshotId, TreeDigest, [u8; 32])> = Vec::new();
    let mut last_committed_sid: Option<SnapshotId> = None;

    for (name, recipe) in &manifest.artifacts {
        if let Some(ref only_name) = opts.artifact
            && only_name != name
        {
            continue;
        }

        // Without `--update`, preserve existing locked entry if `recipe_digest` still matches!
        if !opts.update
            && let Some(ref ex) = existing_lock
            && let Some(ex_art) = ex.find(name)
            && ex_art.recipe_digest == recipe.recipe_digest
        {
            let td = TreeDigest::parse_canonical(&ex_art.output.tree_digest)?;
            next_locked.insert(name.clone(), ex_art.clone());
            // Defer `lockfile_roots` refresh until AFTER `loom.lock` is written atomically!
            if let Some(snap) = cat.find_snapshot_for_tree(td)? {
                let rd_bytes = parse_recipe_digest_bytes(&recipe.recipe_digest)?;
                pending_lock_roots.push((
                    name.clone(),
                    snap.snapshot_id.clone(),
                    td,
                    rd_bytes,
                ));
                summaries.push(LockArtifactSummary {
                    name: name.clone(),
                    tree_digest: td,
                    snapshot_id: Some(snap.snapshot_id),
                    preserved_from_existing_lock: true,
                    logical_bytes: snap.logical_bytes,
                    new_chunk_bytes: 0,
                    reused_chunk_bytes: 0,
                });
            } else {
                summaries.push(LockArtifactSummary {
                    name: name.clone(),
                    tree_digest: td,
                    snapshot_id: None,
                    preserved_from_existing_lock: true,
                    logical_bytes: 0,
                    new_chunk_bytes: 0,
                    reused_chunk_bytes: 0,
                });
            }
            continue;
        }

        // Acquire, unpack, validate trust boundaries, and compute portability facts.
        let acquired = acquire_and_ingest_recipe(
            recipe,
            &manifest.project_dir,
            &paths.tmp_dir,
            &blob_store,
            &ExpectedSource::default(),
            &opts.limits,
        )?;

        let tree_map: HashMap<TreeDigest, Tree> = acquired
            .built
            .trees
            .iter()
            .map(|(d, t, _)| (*d, t.clone()))
            .collect();
        let port_diag = compute_tree_portability(acquired.built.root_tree_digest, &tree_map)?;
        enforce_declared_platforms(name, &recipe.platforms, &port_diag)?;

        let rd_bytes = parse_recipe_digest_bytes(&recipe.recipe_digest)?;
        let snapshot_id = SnapshotId::generate();
        let now = unix_now();
        let snap = SnapshotRow {
            snapshot_id: snapshot_id.clone(),
            root_tree_digest: acquired.built.root_tree_digest,
            origin: "remote_recipe".to_owned(),
            created_at: now,
            logical_bytes: acquired.built.logical_bytes,
            recipe_digest: Some(rd_bytes),
            source_summary: Some(format_source_summary(&recipe.source)),
        };

        crate::fs_meta::sync_dir_barrier(&paths.chunks_dir)?;
        cat.commit_snapshot(
            &snap,
            &acquired.built.trees,
            &acquired.built.maps,
            &acquired.built.snapshot_maps,
            None,
        )?;
        cat.upsert_usage_cost(&snapshot_id, acquired.acquisition_cost)?;
        pending_lock_roots.push((
            name.clone(),
            snapshot_id.clone(),
            acquired.built.root_tree_digest,
            rd_bytes,
        ));
        last_committed_sid = Some(snapshot_id.clone());

        let locked_source = match &recipe.source {
            RecipeSource::Https { url, .. } => LockedSource::Https {
                url: url.clone(),
                size: acquired.source_digest.size,
                blake3: acquired.source_digest.blake3.clone(),
                sha256: acquired.source_digest.sha256.clone(),
            },
            RecipeSource::Path { rel_path } => LockedSource::Path {
                path: rel_path.clone(),
                size: acquired.source_digest.size,
                blake3: acquired.source_digest.blake3.clone(),
                sha256: acquired.source_digest.sha256.clone(),
            },
        };

        next_locked.insert(
            name.clone(),
            LockedArtifact {
                name: name.clone(),
                recipe_digest: recipe.recipe_digest.clone(),
                platforms: recipe.platforms.clone(),
                source: locked_source,
                pipeline: recipe.pipeline.to_locked_pipeline(),
                output: LockedOutput {
                    wire_version: 1,
                    tree_digest: acquired.built.root_tree_digest.to_canonical(),
                },
                portability: port_diag.facts,
            },
        );

        summaries.push(LockArtifactSummary {
            name: name.clone(),
            tree_digest: acquired.built.root_tree_digest,
            snapshot_id: Some(snapshot_id),
            preserved_from_existing_lock: false,
            logical_bytes: acquired.built.logical_bytes,
            new_chunk_bytes: acquired.built.new_chunk_bytes,
            reused_chunk_bytes: acquired.built.reused_chunk_bytes,
        });
    }

    let keep_names: HashSet<String> = next_locked.keys().cloned().collect();
    let lockfile = LoomLock {
        schema: RECIPE_SCHEMA_V1,
        artifacts: next_locked.into_values().collect(),
    };
    // Write `loom.lock` atomically FIRST, then update & prune `lockfile_roots` so a partial
    // failure never corrupts Tier 2 protection for the existing lockfile!
    lockfile.write_atomic(&manifest.lock_path)?;

    for (name, sid, td, rd_bytes) in &pending_lock_roots {
        cat.upsert_lockfile_root_durable(&manifest.lock_path, name, sid, *td, rd_bytes)?;
    }
    cat.prune_stale_lockfile_rows(&manifest.lock_path, &keep_names)?;

    // Opportunistic bounded auto-GC reusing our already-held `ExclusiveLock`!
    opportunistic_auto_gc_locked(paths, &mut cat, &blob_store, last_committed_sid)?;

    Ok(LockReport {
        lock_path: manifest.lock_path,
        artifacts: summaries,
        elapsed_ms: started.elapsed().as_millis(),
    })
}

pub fn fetch_manifest(paths: &StorePaths, opts: FetchOptions) -> Result<FetchReport> {
    let started = Instant::now();
    let manifest_path = LoomManifest::resolve_manifest_path(opts.manifest_path.as_deref())?;
    let manifest = LoomManifest::load(&manifest_path, opts.limits.allow_http_for_tests)?;
    let lockfile = load_and_verify_lockfile(&manifest, opts.artifact.as_deref(), opts.frozen)?;
    let lock_keep_names: HashSet<String> =
        lockfile.artifacts.iter().map(|a| a.name.clone()).collect();

    let target_names: Vec<String> = match &opts.artifact {
        Some(n) => vec![n.clone()],
        None => manifest.artifacts.keys().cloned().collect(),
    };

    // Fast path under LOCK_SH: check if all requested artifacts are already cached locally.
    let mut shared = paths.acquire_shared()?;
    if !list_journal_files(&paths.journal_dir)?.is_empty() {
        drop(shared);
        let excl = paths.acquire_exclusive()?;
        run_startup_recovery_if_needed(paths, &excl)?;
        drop(excl);
        shared = paths.acquire_shared()?;
    }

    let mut summaries = Vec::new();
    let mut missing = Vec::new();
    {
        let cat = match Catalog::open_writable(&paths.catalog_path) {
            Ok(c) => c,
            Err(_) => Catalog::open_readonly(&paths.catalog_path)?,
        };
        let blob_store =
            LooseBlobStore::open_readonly(paths.chunks_dir.clone(), paths.tmp_dir.clone());
        for name in &target_names {
            let locked = lockfile.find(name).ok_or_else(|| LoomError::LockfileDrift {
                path: manifest.lock_path.clone(),
                reason: format!("artifact `{name}` missing from `loom.lock`"),
            })?;
            let td = TreeDigest::parse_canonical(&locked.output.tree_digest)?;
            if let Some(snap) = find_complete_cached_snapshot(&cat, &blob_store, td)? {
                let rd_bytes = parse_recipe_digest_bytes(&locked.recipe_digest)?;
                cat.upsert_lockfile_root_durable(
                    &manifest.lock_path,
                    name,
                    &snap.snapshot_id,
                    td,
                    &rd_bytes,
                )?;
                cat.record_advisory_usage(&snap.snapshot_id);
                summaries.push(FetchArtifactSummary {
                    name: name.clone(),
                    snapshot_id: snap.snapshot_id,
                    tree_digest: td,
                    cache_hit: true,
                    logical_bytes: snap.logical_bytes,
                    new_chunk_bytes: 0,
                    reused_chunk_bytes: 0,
                });
            } else {
                missing.push(name.clone());
            }
        }
    }
    drop(shared);

    // Cold misses: release LOCK_SH -> acquire LOCK_EX -> re-check -> acquire & commit!
    if !missing.is_empty() {
        let excl = paths.acquire_exclusive()?;
        run_startup_recovery_if_needed(paths, &excl)?;
        let mut cat = Catalog::open_writable(&paths.catalog_path)?;
        let blob_store = LooseBlobStore::new(paths.chunks_dir.clone(), paths.tmp_dir.clone())?;
        let mut last_sid = None;

        for name in &missing {
            let recipe = &manifest.artifacts[name];
            let locked = lockfile.find(name).expect("verified above");
            let summary = fetch_one_locked_under_excl(
                paths,
                &mut cat,
                &blob_store,
                &manifest,
                recipe,
                locked,
                &opts.limits,
            )?;
            last_sid = Some(summary.snapshot_id.clone());
            summaries.push(summary);
        }
        cat.prune_stale_lockfile_rows(&manifest.lock_path, &lock_keep_names)?;

        opportunistic_auto_gc_locked(paths, &mut cat, &blob_store, last_sid)?;
    }

    summaries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(FetchReport {
        lock_path: manifest.lock_path,
        artifacts: summaries,
        elapsed_ms: started.elapsed().as_millis(),
    })
}

/// Fetch one locked artifact under an already-held `ExclusiveLock` (re-checking cache first).
#[allow(clippy::too_many_arguments)]
pub(crate) fn fetch_one_locked_under_excl(
    paths: &StorePaths,
    cat: &mut Catalog,
    blob_store: &LooseBlobStore,
    manifest: &LoomManifest,
    recipe: &ArtifactRecipe,
    locked: &LockedArtifact,
    limits: &AcquisitionLimits,
) -> Result<FetchArtifactSummary> {
    let expected_td = TreeDigest::parse_canonical(&locked.output.tree_digest)?;
    let rd_bytes = parse_recipe_digest_bytes(&locked.recipe_digest)?;

    // Re-check catalog after acquiring LOCK_EX (prevents redundant work after lock transition).
    if let Some(snap) = find_complete_cached_snapshot(cat, blob_store, expected_td)? {
        cat.upsert_lockfile_root_durable(
            &manifest.lock_path,
            &recipe.name,
            &snap.snapshot_id,
            expected_td,
            &rd_bytes,
        )?;
        return Ok(FetchArtifactSummary {
            name: recipe.name.clone(),
            snapshot_id: snap.snapshot_id,
            tree_digest: expected_td,
            cache_hit: true,
            logical_bytes: snap.logical_bytes,
            new_chunk_bytes: 0,
            reused_chunk_bytes: 0,
        });
    }

    let expected_source = ExpectedSource {
        size: Some(locked.source.size()),
        blake3: Some(locked.source.blake3().to_owned()),
        sha256: Some(locked.source.sha256().to_owned()),
    };

    let acquired = acquire_and_ingest_recipe(
        recipe,
        &manifest.project_dir,
        &paths.tmp_dir,
        blob_store,
        &expected_source,
        limits,
    )?;

    // Deterministic rebuild invariant (RFC 0004 §2): assert computed TreeDigest == locked TreeDigest!
    if acquired.built.root_tree_digest != expected_td {
        return Err(LoomError::DigestMismatch {
            kind: "rebuilt recipe Tree",
            expected: expected_td.to_canonical(),
            actual: acquired.built.root_tree_digest.to_canonical(),
        });
    }

    let snapshot_id = SnapshotId::generate();
    let snap = SnapshotRow {
        snapshot_id: snapshot_id.clone(),
        root_tree_digest: expected_td,
        origin: "remote_recipe".to_owned(),
        created_at: unix_now(),
        logical_bytes: acquired.built.logical_bytes,
        recipe_digest: Some(rd_bytes),
        source_summary: Some(format_source_summary(&recipe.source)),
    };

    crate::fs_meta::sync_dir_barrier(&paths.chunks_dir)?;
    cat.commit_snapshot(
        &snap,
        &acquired.built.trees,
        &acquired.built.maps,
        &acquired.built.snapshot_maps,
        None,
    )?;
    cat.upsert_usage_cost(&snapshot_id, acquired.acquisition_cost)?;
    cat.upsert_lockfile_root_durable(
        &manifest.lock_path,
        &recipe.name,
        &snapshot_id,
        expected_td,
        &rd_bytes,
    )?;

    Ok(FetchArtifactSummary {
        name: recipe.name.clone(),
        snapshot_id,
        tree_digest: expected_td,
        cache_hit: false,
        logical_bytes: acquired.built.logical_bytes,
        new_chunk_bytes: acquired.built.new_chunk_bytes,
        reused_chunk_bytes: acquired.built.reused_chunk_bytes,
    })
}

pub(crate) fn load_and_verify_lockfile(
    manifest: &LoomManifest,
    artifact_filter: Option<&str>,
    frozen: bool,
) -> Result<LoomLock> {
    if !manifest.lock_path.exists() {
        return Err(LoomError::LockfileDrift {
            path: manifest.lock_path.clone(),
            reason: "lockfile does not exist".to_owned(),
        });
    }
    let lockfile = LoomLock::load(&manifest.lock_path)?;
    // When `--frozen` is passed, enforce full-manifest strict parity (no missing, drifted, or
    // extra orphaned entries in `loom.lock`, even when scoped by `--artifact` or `checkout`).
    for (name, recipe) in &manifest.artifacts {
        if !frozen
            && let Some(only) = artifact_filter
            && only != name
        {
            continue;
        }
        let Some(locked) = lockfile.find(name) else {
            return Err(LoomError::LockfileDrift {
                path: manifest.lock_path.clone(),
                reason: format!("artifact `{name}` in `loom.toml` is missing from `loom.lock`"),
            });
        };
        if locked.recipe_digest != recipe.recipe_digest {
            return Err(LoomError::LockfileDrift {
                path: manifest.lock_path.clone(),
                reason: format!(
                    "artifact `{name}` changed in `loom.toml` (recipe_digest drift)"
                ),
            });
        }
    }
    if frozen {
        for locked in &lockfile.artifacts {
            if !manifest.artifacts.contains_key(&locked.name) {
                return Err(LoomError::LockfileDrift {
                    path: manifest.lock_path.clone(),
                    reason: format!(
                        "`--frozen`: stale artifact `{}` in `loom.lock` is no longer in `loom.toml`",
                        locked.name
                    ),
                });
            }
        }
    }
    Ok(lockfile)
}

/// Verify an existing cached snapshot for `tree_digest` has every referenced chunk present in `blob_store`.
pub(crate) fn find_complete_cached_snapshot(
    cat: &Catalog,
    blob_store: &dyn BlobStore,
    tree_digest: TreeDigest,
) -> Result<Option<SnapshotRow>> {
    let Some(snap) = cat.find_snapshot_for_tree(tree_digest)? else {
        return Ok(None);
    };
    let mut stmt = cat
        .conn()
        .prepare(
            "SELECT DISTINCT mc.chunk_digest
             FROM snapshot_maps sm
             JOIN map_chunks mc ON mc.map_kind = sm.map_kind AND mc.map_digest = sm.map_digest
             WHERE sm.snapshot_id = ?1",
        )
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
    for row in stmt
        .query_map(params![snap.snapshot_id.as_str()], |r| r.get::<_, Vec<u8>>(0))
        .map_err(|e| LoomError::Catalog(e.to_string()))?
    {
        let b = row.map_err(|e| LoomError::Catalog(e.to_string()))?;
        let arr: [u8; 32] = b.try_into().map_err(|_| {
            LoomError::Catalog("corrupt chunk_digest in map_chunks".to_owned())
        })?;
        if !blob_store.contains(ChunkDigest(arr))? {
            return Ok(None);
        }
    }
    Ok(Some(snap))
}

pub(crate) fn parse_recipe_digest_bytes(canonical: &str) -> Result<[u8; 32]> {
    let hex = canonical
        .strip_prefix("blake3:")
        .ok_or_else(|| LoomError::Wire(format!("invalid recipe_digest `{canonical}`")))?;
    crate::wire::decode_hex_32(hex)
}

fn format_source_summary(src: &RecipeSource) -> String {
    match src {
        RecipeSource::Https { url, .. } => url.clone(),
        RecipeSource::Path { rel_path } => format!("path:{rel_path}"),
    }
}

// ============================================================================
// Three-Tier Reachability, GDSF Cost/Frequency Eviction, & Auto-GC
// ============================================================================

#[derive(Debug, Clone)]
pub(crate) struct LockfileRow {
    pub(crate) lockfile_path: String,
    pub(crate) artifact_name: String,
    pub(crate) snapshot_id: String,
    pub(crate) tree_digest: TreeDigest,
    pub(crate) volume_root: Option<String>,
}

#[derive(Debug)]
pub(crate) struct VerifiedLockfiles {
    pub(crate) live_rows: Vec<LockfileRow>,
    pub(crate) stale_keys: Vec<(String, String)>,
    pub(crate) unreadable_reasons: BTreeMap<String, String>,
}

fn verify_lockfile_roots_on_disk(cat: &Catalog) -> Result<VerifiedLockfiles> {
    verify_lockfile_roots_impl(cat, None)
}

pub(crate) fn verify_lockfile_roots_with_collector(
    cat: &Catalog,
    warnings: &crate::diag::WarningCollector,
) -> Result<VerifiedLockfiles> {
    verify_lockfile_roots_impl(cat, Some(warnings))
}

fn verify_lockfile_roots_impl(
    cat: &Catalog,
    warnings: Option<&crate::diag::WarningCollector>,
) -> Result<VerifiedLockfiles> {
    let record_warning = |w: crate::diag::LoomWarning| {
        if let Some(c) = warnings {
            c.push(w);
        } else {
            crate::diag::emit_warning(w);
        }
    };
    let mut rows = Vec::new();
    {
        let sql = if cat.schema_version() >= 2 {
            "SELECT lockfile_path, artifact_name, snapshot_id, tree_digest, volume_root FROM lockfile_roots"
        } else {
            "SELECT lockfile_path, artifact_name, snapshot_id, tree_digest, NULL FROM lockfile_roots"
        };
        let mut stmt = cat
            .conn()
            .prepare(sql)
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        for r in stmt
            .query_map([], |r| {
                let lp: String = r.get(0)?;
                let an: String = r.get(1)?;
                let sid: String = r.get(2)?;
                let td_v: Vec<u8> = r.get(3)?;
                let vr: Option<String> = r.get(4)?;
                Ok((lp, an, sid, td_v, vr))
            })
            .map_err(|e| LoomError::Catalog(e.to_string()))?
        {
            let (lp, an, sid, td_v, vr) = r.map_err(|e| LoomError::Catalog(e.to_string()))?;
            let arr: [u8; 32] = td_v.try_into().map_err(|_| {
                LoomError::Catalog("corrupt tree_digest in lockfile_roots".to_owned())
            })?;
            rows.push(LockfileRow {
                lockfile_path: lp,
                artifact_name: an,
                snapshot_id: sid,
                tree_digest: TreeDigest(arr),
                volume_root: vr,
            });
        }
    }

    // Group by lockfile_path so each `loom.lock` is parsed at most once.
    let mut by_path: BTreeMap<String, Vec<LockfileRow>> = BTreeMap::new();
    for row in rows {
        by_path
            .entry(row.lockfile_path.clone())
            .or_default()
            .push(row);
    }

    let mut live_rows = Vec::new();
    let mut stale_keys = Vec::new();
    let mut unreadable_reasons = BTreeMap::new();

    for (path_str, group) in by_path {
        let p = Path::new(&path_str);
        match fs::read_to_string(p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // RFC 0006 §5: Check whether the registered volume/mountpoint is absent
                // before classifying ENOENT as Stale, so disconnected external drives are
                // retained conservatively instead of pruned!
                let recorded_vr = group.iter().find_map(|r| r.volume_root.clone());
                let effective_vr = recorded_vr.or_else(|| crate::catalog::detect_volume_root(p));
                if let Some(vr) = effective_vr
                    && !Path::new(&vr).exists()
                {
                    let reason = format!("volume `{vr}` is not mounted");
                    record_warning(crate::diag::LoomWarning::UnreadableLockfile {
                        path: p.to_path_buf(),
                        reason: reason.clone(),
                    });
                    unreadable_reasons.insert(path_str, reason);
                    live_rows.extend(group);
                } else {
                    // Confirmed missing on a mounted volume -> mark all rows stale.
                    for r in group {
                        stale_keys.push((r.lockfile_path, r.artifact_name));
                    }
                }
            }
            Err(e) => {
                // Transient I/O error (e.g. unmounted external drive) -> retain conservatively!
                let reason = e.to_string();
                record_warning(crate::diag::LoomWarning::UnreadableLockfile {
                    path: p.to_path_buf(),
                    reason: reason.clone(),
                });
                unreadable_reasons.insert(path_str, reason);
                live_rows.extend(group);
            }
            Ok(text) => match toml::from_str::<LoomLock>(&text) {
                Ok(lf) if lf.schema == RECIPE_SCHEMA_V1 => {
                    for r in group {
                        let still_referenced = lf.find(&r.artifact_name).is_some_and(|a| {
                            TreeDigest::parse_canonical(&a.output.tree_digest)
                                .ok()
                                .is_some_and(|td| td == r.tree_digest)
                        });
                        if still_referenced {
                            live_rows.push(r);
                        } else {
                            stale_keys.push((r.lockfile_path, r.artifact_name));
                        }
                    }
                }
                Ok(lf) => {
                    let reason = format!("unsupported lockfile schema version {}", lf.schema);
                    record_warning(crate::diag::LoomWarning::CorruptLockfile {
                        path: p.to_path_buf(),
                        reason: reason.clone(),
                    });
                    unreadable_reasons.insert(path_str, reason);
                    live_rows.extend(group);
                }
                Err(e) => {
                    let reason = e.to_string();
                    record_warning(crate::diag::LoomWarning::CorruptLockfile {
                        path: p.to_path_buf(),
                        reason: reason.clone(),
                    });
                    unreadable_reasons.insert(path_str, reason);
                    live_rows.extend(group);
                }
            },
        }
    }

    Ok(VerifiedLockfiles {
        live_rows,
        stale_keys,
        unreadable_reasons,
    })
}

/// Collect the exact map of `chunk_digest -> chunk_len` reachable from a snapshot via `snapshot_maps`.
fn snapshot_chunk_sizes(cat: &Catalog, snapshot_id: &str) -> Result<HashMap<ChunkDigest, u64>> {
    let mut map = HashMap::new();
    let mut stmt = cat
        .conn()
        .prepare_cached(
            "SELECT mc.chunk_digest, mc.length
             FROM snapshot_maps sm
             JOIN map_chunks mc ON mc.map_kind = sm.map_kind AND mc.map_digest = sm.map_digest
             WHERE sm.snapshot_id = ?1",
        )
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
    for r in stmt
        .query_map(params![snapshot_id], |r| {
            Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?))
        })
        .map_err(|e| LoomError::Catalog(e.to_string()))?
    {
        let (dv, len) = r.map_err(|e| LoomError::Catalog(e.to_string()))?;
        let arr: [u8; 32] = dv
            .try_into()
            .map_err(|_| LoomError::Catalog("corrupt chunk_digest in map_chunks".to_owned()))?;
        map.insert(ChunkDigest(arr), len as u64);
    }
    Ok(map)
}

#[derive(Debug, Clone)]
struct Tier3Candidate {
    snapshot_id: String,
    origin: String,
    created_at: i64,
    last_used_at: i64,
    decayed_freq: f64,
    acquisition_cost: f64,
    chunks: HashMap<ChunkDigest, u64>,
}

/// Full three-tier RFC 0004 GC (callable with `--dry-run`, `--cache-budget`, `--prune-cache`).
pub fn gc_three_tier(paths: &StorePaths, opts: GcOptions) -> Result<ExtendedGcReport> {
    if opts.dry_run {
        // Strictly non-creating inspection: never create store directories, lock files,
        // or SQLite files during `--dry-run`.
        let cfg = LoomConfig::load_for_store(&paths.root)?;
        let budget = if opts.prune_cache {
            0
        } else {
            opts.cache_budget_override.unwrap_or(cfg.cache_budget_bytes)
        };
        match crate::catalog::open_store_readonly(paths)? {
            crate::catalog::StoreOpenState::Absent => {
                return Ok(ExtendedGcReport {
                    base: GcReport {
                        dry_run: true,
                        ..GcReport::default()
                    },
                    tier1_roots: 0,
                    tier2_live_lockfiles: 0,
                    stale_lockfile_rows_pruned: 0,
                    tier3_band_a_evicted: 0,
                    tier3_band_b_evicted: 0,
                    tier3_retained: 0,
                    evictable_bytes_before: 0,
                    evictable_bytes_after: 0,
                    budget_bytes: budget,
                    catalog_chunks_removed: 0,
                    catalog_bytes_freed: 0,
                    orphan_chunks_removed: 0,
                    orphan_bytes_freed: 0,
                    unreadable_journals: Vec::new(),
                });
            }
            crate::catalog::StoreOpenState::Ready(mut ro) => {
                let blob_store = LooseBlobStore::open_readonly(
                    paths.chunks_dir.clone(),
                    paths.tmp_dir.clone(),
                );
                return run_three_tier_gc_locked(paths, &mut ro.catalog, &blob_store, &opts);
            }
            other => return Err(other.into_error(paths).unwrap()),
        }
    }

    let lock = paths.acquire_exclusive()?;
    run_startup_recovery_if_needed(paths, &lock)?;
    let mut cat = Catalog::open_writable(&paths.catalog_path)?;
    let blob_store = LooseBlobStore::new(paths.chunks_dir.clone(), paths.tmp_dir.clone())?;
    run_three_tier_gc_locked(paths, &mut cat, &blob_store, &opts)
}

/// Opportunistic bounded auto-GC (`1.10x` high-water -> `0.90x` low-water) reusing the mutator's
/// already-held `ExclusiveLock` + `Catalog` (RFC 0004 §6: never opens a second flock!).
pub(crate) fn opportunistic_auto_gc_locked(
    paths: &StorePaths,
    cat: &mut Catalog,
    blob_store: &LooseBlobStore,
    protect_snapshot: Option<SnapshotId>,
) -> Result<Option<ExtendedGcReport>> {
    let cfg = LoomConfig::load_for_store(&paths.root)?;
    if !cfg.auto_gc {
        return Ok(None);
    }
    let budget = cfg.cache_budget_bytes;
    let high_water = budget.saturating_add(budget / 10);
    let low_water = budget.saturating_sub(budget / 10);

    // Fast in-DB check of Tier 3 logical bytes before scanning lockfiles or disk!
    let tier3_logical: i64 = cat
        .conn()
        .query_row(
            "SELECT COALESCE(SUM(s.logical_bytes), 0)
             FROM snapshots s
             WHERE NOT EXISTS (SELECT 1 FROM pins p WHERE p.snapshot_id = s.snapshot_id)
               AND NOT EXISTS (SELECT 1 FROM lockfile_roots lr WHERE lr.snapshot_id = s.snapshot_id)",
            [],
            |r| r.get(0),
        )
        .map_err(|e| LoomError::Catalog(e.to_string()))?;

    if (tier3_logical as u64) <= high_water {
        return Ok(None);
    }

    let report = run_three_tier_gc_locked(
        paths,
        cat,
        blob_store,
        &GcOptions {
            dry_run: false,
            cache_budget_override: Some(low_water),
            high_water_trigger: Some(high_water),
            prune_cache: false,
            protect_snapshot,
        },
    )?;
    if report.base.snapshots_removed == 0 && report.base.chunks_removed == 0 {
        return Ok(None);
    }
    Ok(Some(report))
}

pub(crate) fn run_three_tier_gc_locked(
    paths: &StorePaths,
    cat: &mut Catalog,
    blob_store: &LooseBlobStore,
    opts: &GcOptions,
) -> Result<ExtendedGcReport> {
    let cfg = LoomConfig::load_for_store(&paths.root)?;
    let budget = if opts.prune_cache {
        0
    } else {
        opts.cache_budget_override.unwrap_or(cfg.cache_budget_bytes)
    };

    // 1. Collect Tier 1 roots: live `journal/*.loom-journal` + all `pins` (`active` & `reserved`).
    // In `--dry-run` mode, record unreadable journals so callers still see the preview + exact
    // blocker list (RFC 0006 §5); in mutating mode, refuse immediately before deleting anything.
    let mut journal_snap_ids: HashSet<String> = HashSet::new();
    let mut unreadable_journals: Vec<UnreadableJournalEntry> = Vec::new();
    for jp in list_journal_files(&paths.journal_dir)? {
        match read_journal_file(&jp) {
            Ok(j) => {
                journal_snap_ids.insert(j.snapshot_id);
            }
            Err(e) if opts.dry_run => {
                let reason = e.to_string();
                crate::diag::emit_warning(crate::diag::LoomWarning::UnreadableJournal {
                    path: jp.clone(),
                    reason: reason.clone(),
                });
                unreadable_journals.push(UnreadableJournalEntry { path: jp, reason });
            }
            Err(e) => return Err(e),
        }
    }

    let mut tier1_snaps: HashSet<String> = journal_snap_ids.clone();
    {
        let mut stmt = cat
            .conn()
            .prepare("SELECT DISTINCT snapshot_id FROM pins")
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        for r in stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| LoomError::Catalog(e.to_string()))?
        {
            tier1_snaps.insert(r.map_err(|e| LoomError::Catalog(e.to_string()))?);
        }
    }

    // 2. Verify Tier 2 `lockfile_roots` on disk.
    let verified_lf = verify_lockfile_roots_on_disk(cat)?;
    let mut tier2_snaps: HashSet<String> = HashSet::new();
    let mut live_lockfile_paths: HashSet<&str> = HashSet::new();
    for row in &verified_lf.live_rows {
        tier2_snaps.insert(row.snapshot_id.clone());
        live_lockfile_paths.insert(&row.lockfile_path);
    }

    // 3. Reconcile `snapshots/*.meta` files on disk (RFC 0002 / RFC 0004 §6).
    let mut stale_meta_paths: Vec<PathBuf> = Vec::new();
    if paths.snapshots_dir.exists() {
        for entry in fs::read_dir(&paths.snapshots_dir)? {
            let entry = entry?;
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("meta") {
                continue;
            }
            let export = read_meta_file(&p)?;
            let sid = &export.snapshot_id;
            if cat.get_snapshot(sid)?.is_none() {
                return Err(LoomError::UnindexedMeta { path: p });
            }
            let has_pins = !cat.list_pins_for_snapshot(sid)?.is_empty();
            let has_journal = journal_snap_ids.contains(sid.as_str());
            if !has_pins && !has_journal {
                stale_meta_paths.push(p);
            }
        }
    }

    // 4. Compute protected chunk set `P = C(Tier 1 ∪ Tier 2)` and gather Tier 3 candidates.
    //    NOTE: `opts.protect_snapshot` is NOT added to `P`; if it is Tier 3, its chunks stay in `U`
    //    (so `evictable_bytes_before` accurately counts them!) and it is only excluded from eviction
    //    victim selection below (RFC 0004 §6 Step 4).
    let protected_snaps: HashSet<String> = tier1_snaps.union(&tier2_snaps).cloned().collect();
    let mut protected_chunks: HashSet<ChunkDigest> = HashSet::new();
    for sid in &protected_snaps {
        for cd in snapshot_chunk_sizes(cat, sid)?.into_keys() {
            protected_chunks.insert(cd);
        }
    }

    // Fetch all snapshots + usage telemetry.
    let mut all_snapshots: Vec<(String, TreeDigest, String, i64, i64, f64, f64)> = Vec::new();
    {
        let mut stmt = cat
            .conn()
            .prepare(
                "SELECT s.snapshot_id, s.root_tree_digest, s.origin, s.created_at,
                        COALESCE(u.last_used_at, s.created_at),
                        COALESCE(u.decayed_freq, 1.0),
                        COALESCE(u.acquisition_cost, 1.0)
                 FROM snapshots s
                 LEFT JOIN usage u ON u.snapshot_id = s.snapshot_id",
            )
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        for r in stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, f64>(5)?,
                    r.get::<_, f64>(6)?,
                ))
            })
            .map_err(|e| LoomError::Catalog(e.to_string()))?
        {
            let (sid, tdv, origin, cat_ts, lu_ts, df, cost) =
                r.map_err(|e| LoomError::Catalog(e.to_string()))?;
            let td = TreeDigest(tdv.try_into().map_err(|_| {
                LoomError::Catalog("corrupt root_tree_digest in snapshots".to_owned())
            })?);
            all_snapshots.push((sid, td, origin, cat_ts, lu_ts, df, cost));
        }
    }

    let mut tier3_candidates: Vec<Tier3Candidate> = Vec::new();
    let mut u_refcount: HashMap<ChunkDigest, (u64, usize)> = HashMap::new(); // digest -> (len, refcount)

    for (sid, _, origin, created_at, last_used_at, decayed_freq, acquisition_cost) in &all_snapshots {
        if protected_snaps.contains(sid) {
            continue;
        }
        let all_c = snapshot_chunk_sizes(cat, sid)?;
        let mut evictable_c = HashMap::new();
        for (cd, len) in all_c {
            if !protected_chunks.contains(&cd) {
                evictable_c.insert(cd, len);
                u_refcount
                    .entry(cd)
                    .and_modify(|e| e.1 += 1)
                    .or_insert((len, 1));
            }
        }
        tier3_candidates.push(Tier3Candidate {
            snapshot_id: sid.clone(),
            origin: origin.clone(),
            created_at: *created_at,
            last_used_at: *last_used_at,
            decayed_freq: decayed_freq.max(0.01),
            acquisition_cost: acquisition_cost.max(1.0),
            chunks: evictable_c,
        });
    }

    let evictable_bytes_before: u64 = u_refcount.values().map(|(len, _)| *len).sum();
    let mut evictable_bytes_now = evictable_bytes_before;

    // 5. GDSF eviction over Band A (`remote_recipe`) strictly before Band B (unnamed local snapshots).
    //    When `high_water_trigger` is set (opportunistic auto-GC), skip eviction completely unless
    //    exact physical `evictable_bytes_before > high_water` (hysteresis)!
    let mut evicted_snaps: HashSet<String> = HashSet::new();
    let mut band_a_evicted: usize = 0;
    let mut band_b_evicted: usize = 0;
    let trigger_threshold = opts.high_water_trigger.unwrap_or(budget);
    let now_secs = unix_now();
    let protected_current_sid = opts.protect_snapshot.as_ref().map(SnapshotId::as_str);

    if opts.prune_cache || evictable_bytes_now > trigger_threshold {
        for is_band_a in [true, false] {
            loop {
                if !opts.prune_cache && evictable_bytes_now <= budget {
                    break;
                }
                // Pick remaining candidate in this band with lowest cost/frequency/recency GDSF
                // score using fractional attributed bytes over current `u_refcount` and 7-day
                // exponential time-decay on frequency.
                let mut best_idx: Option<usize> = None;
                let mut best_score = f64::INFINITY;

                for (idx, cand) in tier3_candidates.iter().enumerate() {
                    if evicted_snaps.contains(&cand.snapshot_id) {
                        continue;
                    }
                    if protected_current_sid == Some(cand.snapshot_id.as_str()) {
                        continue;
                    }
                    let cand_is_band_a = cand.origin == "remote_recipe";
                    if cand_is_band_a != is_band_a {
                        continue;
                    }
                    let attributed_bytes: f64 = cand
                        .chunks
                        .iter()
                        .filter_map(|(cd, &len)| {
                            u_refcount.get(cd).and_then(|&(_, rc)| {
                                if rc > 0 {
                                    Some((len as f64) / (rc as f64))
                                } else {
                                    None
                                }
                            })
                        })
                        .sum();
                    let denom = attributed_bytes.max(GDSF_SIZE_FLOOR_BYTES);
                    let age_days =
                        (now_secs.saturating_sub(cand.last_used_at).max(0) as f64) / 86_400.0;
                    let decayed = (cand.decayed_freq * 0.5_f64.powf(age_days / 7.0)).max(1e-9);
                    let score = (decayed * cand.acquisition_cost) / denom;

                    let better = match best_idx {
                        None => true,
                        Some(b_idx) => {
                            let prev = &tier3_candidates[b_idx];
                            score < best_score
                                || ((score - best_score).abs() <= f64::EPSILON
                                    && (cand.last_used_at, cand.created_at, &cand.snapshot_id)
                                        < (prev.last_used_at, prev.created_at, &prev.snapshot_id))
                        }
                    };
                    if better {
                        best_idx = Some(idx);
                        best_score = score;
                    }
                }

                let Some(victim_idx) = best_idx else {
                    break;
                };
                let victim = &tier3_candidates[victim_idx];
                evicted_snaps.insert(victim.snapshot_id.clone());
                if is_band_a {
                    band_a_evicted += 1;
                } else {
                    band_b_evicted += 1;
                }

                for cd in victim.chunks.keys() {
                    if let Some((len, rc)) = u_refcount.get_mut(cd) {
                        *rc = rc.saturating_sub(1);
                        if *rc == 0 {
                            evictable_bytes_now = evictable_bytes_now.saturating_sub(*len);
                        }
                    }
                }
            }
        }
    }

    let tier3_retained = tier3_candidates.len().saturating_sub(evicted_snaps.len());

    // 6. Compute exact live snapshot set `R = Tier 1 ∪ Tier 2 ∪ Tier 3 retained`.
    let mut live_snapshots: HashSet<String> = HashSet::new();
    let mut dead_snapshots: Vec<String> = Vec::new();
    let mut reachable_trees: HashSet<[u8; 32]> = HashSet::new();
    let mut tree_stack: Vec<[u8; 32]> = Vec::new();

    for (sid, root_td, _, _, _, _, _) in &all_snapshots {
        if evicted_snaps.contains(sid) {
            dead_snapshots.push(sid.clone());
        } else {
            live_snapshots.insert(sid.clone());
            if reachable_trees.insert(*root_td.as_bytes()) {
                tree_stack.push(*root_td.as_bytes());
            }
        }
    }

    while let Some(td) = tree_stack.pop() {
        let mut stmt = cat
            .conn()
            .prepare_cached(
                "SELECT child_digest FROM tree_edges
                 WHERE parent_kind = 1 AND parent_digest = ?1 AND child_kind = 1",
            )
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        for r in stmt
            .query_map(params![td.as_slice()], |r| r.get::<_, Vec<u8>>(0))
            .map_err(|e| LoomError::Catalog(e.to_string()))?
        {
            let child: [u8; 32] = r
                .map_err(|e| LoomError::Catalog(e.to_string()))?
                .try_into()
                .map_err(|_| LoomError::Catalog("corrupt child_digest".to_owned()))?;
            if reachable_trees.insert(child) {
                tree_stack.push(child);
            }
        }
    }

    let mut reachable_maps: HashSet<[u8; 32]> = HashSet::new();
    for sid in &live_snapshots {
        let mut stmt = cat
            .conn()
            .prepare_cached("SELECT map_digest FROM snapshot_maps WHERE snapshot_id = ?1")
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        for r in stmt
            .query_map(params![sid], |r| r.get::<_, Vec<u8>>(0))
            .map_err(|e| LoomError::Catalog(e.to_string()))?
        {
            let md: [u8; 32] = r
                .map_err(|e| LoomError::Catalog(e.to_string()))?
                .try_into()
                .map_err(|_| LoomError::Catalog("corrupt map_digest".to_owned()))?;
            reachable_maps.insert(md);
        }
    }

    let mut reachable_chunks: HashSet<ChunkDigest> = HashSet::new();
    for md in &reachable_maps {
        let mut stmt = cat
            .conn()
            .prepare_cached(
                "SELECT chunk_digest FROM map_chunks WHERE map_kind = 2 AND map_digest = ?1",
            )
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        for r in stmt
            .query_map(params![md.as_slice()], |r| r.get::<_, Vec<u8>>(0))
            .map_err(|e| LoomError::Catalog(e.to_string()))?
        {
            let cd: [u8; 32] = r
                .map_err(|e| LoomError::Catalog(e.to_string()))?
                .try_into()
                .map_err(|_| LoomError::Catalog("corrupt chunk_digest".to_owned()))?;
            reachable_chunks.insert(ChunkDigest(cd));
        }
    }

    let mut dead_objects: Vec<(u8, [u8; 32])> = Vec::new();
    {
        let mut stmt = cat
            .conn()
            .prepare("SELECT kind, digest FROM objects")
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        for r in stmt
            .query_map([], |r| Ok((r.get::<_, u8>(0)?, r.get::<_, Vec<u8>>(1)?)))
            .map_err(|e| LoomError::Catalog(e.to_string()))?
        {
            let (kind, dv) = r.map_err(|e| LoomError::Catalog(e.to_string()))?;
            let dig: [u8; 32] = dv
                .try_into()
                .map_err(|_| LoomError::Catalog("corrupt digest in objects".to_owned()))?;
            let keep = match kind {
                KIND_TREE => reachable_trees.contains(&dig),
                KIND_CHUNK_MAP => reachable_maps.contains(&dig),
                _ => false,
            };
            if !keep {
                dead_objects.push((kind, dig));
            }
        }
    }

    let mut all_catalog_chunks: HashSet<ChunkDigest> = HashSet::new();
    {
        let mut stmt = cat
            .conn()
            .prepare("SELECT DISTINCT chunk_digest FROM map_chunks")
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        for r in stmt
            .query_map([], |r| r.get::<_, Vec<u8>>(0))
            .map_err(|e| LoomError::Catalog(e.to_string()))?
        {
            let cd: [u8; 32] = r
                .map_err(|e| LoomError::Catalog(e.to_string()))?
                .try_into()
                .map_err(|_| LoomError::Catalog("corrupt chunk_digest in map_chunks".to_owned()))?;
            all_catalog_chunks.insert(ChunkDigest(cd));
        }
    }

    let dead_chunks: Vec<ChunkDigest> = blob_store
        .list_all()?
        .into_iter()
        .filter(|cd| !reachable_chunks.contains(cd))
        .collect();
    let mut bytes_freed: u64 = 0;
    let mut catalog_chunks_removed: usize = 0;
    let mut catalog_bytes_freed: u64 = 0;
    let mut orphan_chunks_removed: usize = 0;
    let mut orphan_bytes_freed: u64 = 0;
    for cd in &dead_chunks {
        let hex = cd.to_hex();
        let p = paths.chunks_dir.join(&hex[..2]).join(&hex);
        let len = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        bytes_freed += len;
        if all_catalog_chunks.contains(cd) {
            catalog_chunks_removed += 1;
            catalog_bytes_freed += len;
        } else {
            orphan_chunks_removed += 1;
            orphan_bytes_freed += len;
        }
    }

    let mut base = GcReport {
        dry_run: opts.dry_run,
        snapshots_removed: dead_snapshots.len(),
        objects_removed: dead_objects.len(),
        chunks_removed: dead_chunks.len(),
        stale_meta_removed: stale_meta_paths.len(),
        tmp_files_removed: 0,
        bytes_freed,
    };

    if !opts.dry_run {
        // Unlink verified stale `.meta` files BEFORE deleting SQLite snapshots!
        for p in &stale_meta_paths {
            let _ = fs::remove_file(p);
        }
        if !stale_meta_paths.is_empty() {
            sync_dir_barrier(&paths.snapshots_dir)?;
        }

        // Delete SQLite references BEFORE deleting blobs (delete-references-before-blobs!).
        {
            let tx = cat
                .conn_mut()
                .transaction()
                .map_err(|e| LoomError::Catalog(e.to_string()))?;
            for (lp, an) in &verified_lf.stale_keys {
                tx.execute(
                    "DELETE FROM lockfile_roots WHERE lockfile_path = ?1 AND artifact_name = ?2",
                    params![lp, an],
                )
                .map_err(|e| LoomError::Catalog(e.to_string()))?;
            }
            for sid in &dead_snapshots {
                tx.execute("DELETE FROM snapshots WHERE snapshot_id = ?1", params![sid])
                    .map_err(|e| LoomError::Catalog(e.to_string()))?;
            }
            for (kind, dig) in &dead_objects {
                if *kind == KIND_TREE {
                    tx.execute(
                        "DELETE FROM tree_edges WHERE parent_digest = ?1 OR (child_kind = 1 AND child_digest = ?1)",
                        params![dig.as_slice()],
                    )
                    .map_err(|e| LoomError::Catalog(e.to_string()))?;
                } else if *kind == KIND_CHUNK_MAP {
                    tx.execute(
                        "DELETE FROM map_chunks WHERE map_digest = ?1",
                        params![dig.as_slice()],
                    )
                    .map_err(|e| LoomError::Catalog(e.to_string()))?;
                    tx.execute(
                        "DELETE FROM chunk_map_index WHERE map_digest = ?1",
                        params![dig.as_slice()],
                    )
                    .map_err(|e| LoomError::Catalog(e.to_string()))?;
                }
                tx.execute(
                    "DELETE FROM objects WHERE kind = ?1 AND digest = ?2",
                    params![kind, dig.as_slice()],
                )
                .map_err(|e| LoomError::Catalog(e.to_string()))?;
            }
            tx.commit()
                .map_err(|e| LoomError::Catalog(e.to_string()))?;
        }

        // Delete unreachable chunks & stale tmp files.
        for cd in &dead_chunks {
            let _ = blob_store.delete(*cd)?;
        }
        if paths.tmp_dir.exists() {
            for entry in fs::read_dir(&paths.tmp_dir)? {
                let entry = entry?;
                let p = entry.path();
                if p.is_dir() {
                    let _ = fs::remove_dir_all(&p);
                } else {
                    let _ = fs::remove_file(&p);
                }
                base.tmp_files_removed += 1;
            }
        }
    }

    Ok(ExtendedGcReport {
        base,
        tier1_roots: tier1_snaps.len(),
        tier2_live_lockfiles: live_lockfile_paths.len(),
        stale_lockfile_rows_pruned: verified_lf.stale_keys.len(),
        tier3_band_a_evicted: band_a_evicted,
        tier3_band_b_evicted: band_b_evicted,
        tier3_retained,
        evictable_bytes_before,
        evictable_bytes_after: evictable_bytes_now,
        budget_bytes: budget,
        catalog_chunks_removed,
        catalog_bytes_freed,
        orphan_chunks_removed,
        orphan_bytes_freed,
        unreadable_journals,
    })
}

// ============================================================================
// `loom status` / `loom cache` — Disk-Cost Transparency
// ============================================================================

pub fn store_status(paths: &StorePaths) -> Result<StoreStatusReport> {
    // Strictly non-creating inspection: never create store directories, lock files,
    // or SQLite files when checking status.
    let _lock = paths.try_acquire_shared_existing()?;
    let cfg = LoomConfig::load_for_store(&paths.root)?;
    let Some(cat) = Catalog::open_readonly_consistent(&paths.catalog_path)? else {
        if paths.exists_on_disk() {
            return Err(LoomError::Catalog(format!(
                "store at `{}` is missing `catalog.sqlite`; run `loom catalog rebuild`",
                paths.root.display()
            )));
        }
        return Ok(StoreStatusReport {
            store_root: paths.root.clone(),
            store_initialized: false,
            total_chunk_count: 0,
            total_physical_chunk_bytes: 0,
            tier1_protected_bytes: 0,
            tier2_protected_bytes: 0,
            tier3_evictable_bytes: 0,
            cache_budget_bytes: cfg.cache_budget_bytes,
            tier1_pins: Vec::new(),
            tier2_workspaces: Vec::new(),
            tier3_cache: Vec::new(),
            unreadable_journals: Vec::new(),
        });
    };
    let blob_store = LooseBlobStore::open_readonly(paths.chunks_dir.clone(), paths.tmp_dir.clone());

    let all_disk_chunks = blob_store.list_all()?;
    let mut total_physical_chunk_bytes: u64 = 0;
    for cd in &all_disk_chunks {
        let hex = cd.to_hex();
        let p = paths.chunks_dir.join(&hex[..2]).join(&hex);
        if let Ok(m) = fs::metadata(&p) {
            total_physical_chunk_bytes += m.len();
        }
    }

    // Gather all snapshots and their chunk maps.
    let mut snap_info: HashMap<String, SnapshotRow> = HashMap::new();
    let mut snap_chunks: HashMap<String, HashMap<ChunkDigest, u64>> = HashMap::new();
    {
        let mut stmt = cat
            .conn()
            .prepare(
                "SELECT snapshot_id, root_tree_digest, origin, created_at, logical_bytes, recipe_digest, source_summary
                 FROM snapshots",
            )
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        for r in stmt
            .query_map([], |r| {
                let sid: String = r.get(0)?;
                let tdv: Vec<u8> = r.get(1)?;
                let origin: String = r.get(2)?;
                let created_at: i64 = r.get(3)?;
                let logical_bytes: i64 = r.get(4)?;
                let rdv: Option<Vec<u8>> = r.get(5)?;
                let ss: Option<String> = r.get(6)?;
                Ok((sid, tdv, origin, created_at, logical_bytes, rdv, ss))
            })
            .map_err(|e| LoomError::Catalog(e.to_string()))?
        {
            let (sid_s, tdv, origin, created_at, lb, rdv, ss) =
                r.map_err(|e| LoomError::Catalog(e.to_string()))?;
            let sid = SnapshotId::parse(&sid_s)?;
            let td = TreeDigest(
                tdv.try_into()
                    .map_err(|_| LoomError::Catalog("corrupt tree_digest".to_owned()))?,
            );
            let rd = match rdv {
                Some(b) => Some(
                    b.try_into()
                        .map_err(|_| LoomError::Catalog("corrupt recipe_digest".to_owned()))?,
                ),
                None => None,
            };
            snap_chunks.insert(sid_s.clone(), snapshot_chunk_sizes(&cat, &sid_s)?);
            snap_info.insert(
                sid_s,
                SnapshotRow {
                    snapshot_id: sid,
                    root_tree_digest: td,
                    origin,
                    created_at,
                    logical_bytes: lb as u64,
                    recipe_digest: rd,
                    source_summary: ss,
                },
            );
        }
    }

    // Build root groups to compute exact `UniqueBytes(G)` across ALL live roots:
    // Each Tier 1 pin, active sync journal root, Tier 2 workspace (`loom.lock`), and Tier 3 snapshot.
    #[derive(Hash, PartialEq, Eq, Clone)]
    enum GroupKey {
        Pin(i64),
        Journal(String),
        Workspace(String),
        Tier3(String),
    }

    let mut journal_snap_ids: Vec<(String, String)> = Vec::new(); // (op_uuid, snapshot_id)
    let mut unreadable_journals: Vec<UnreadableJournalEntry> = Vec::new();
    for jp in list_journal_files(&paths.journal_dir)? {
        match read_journal_file(&jp) {
            Ok(j) => journal_snap_ids.push((j.op_uuid, j.snapshot_id)),
            Err(e) => {
                let reason = e.to_string();
                crate::diag::emit_warning(crate::diag::LoomWarning::UnreadableJournal {
                    path: jp.clone(),
                    reason: reason.clone(),
                });
                unreadable_journals.push(UnreadableJournalEntry { path: jp, reason });
            }
        }
    }

    let mut pin_rows: Vec<(i64, String, Option<String>, String)> = Vec::new();
    {
        let mut stmt = cat
            .conn()
            .prepare("SELECT pin_id, snapshot_id, name, state FROM pins ORDER BY name ASC, pin_id ASC")
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        for r in stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(|e| LoomError::Catalog(e.to_string()))?
        {
            pin_rows.push(r.map_err(|e| LoomError::Catalog(e.to_string()))?);
        }
    }

    let verified_lf = verify_lockfile_roots_on_disk(&cat)?;
    let mut live_ws_snaps: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut tier2_snap_set: HashSet<String> = HashSet::new();
    for row in &verified_lf.live_rows {
        live_ws_snaps
            .entry(row.lockfile_path.clone())
            .or_default()
            .push(row.snapshot_id.clone());
        tier2_snap_set.insert(row.snapshot_id.clone());
    }
    let mut stale_ws_paths: BTreeMap<String, usize> = BTreeMap::new();
    for (lp, _) in &verified_lf.stale_keys {
        if !live_ws_snaps.contains_key(lp) {
            *stale_ws_paths.entry(lp.clone()).or_insert(0) += 1;
        }
    }

    let mut tier1_snap_set: HashSet<String> = pin_rows.iter().map(|(_, s, _, _)| s.clone()).collect();
    for (_, jsid) in &journal_snap_ids {
        tier1_snap_set.insert(jsid.clone());
    }

    let mut group_chunks: HashMap<GroupKey, HashMap<ChunkDigest, u64>> = HashMap::new();
    let mut global_chunk_holders: HashMap<ChunkDigest, usize> = HashMap::new();

    for (pin_id, sid, _, _) in &pin_rows {
        let chunks = snap_chunks.get(sid).cloned().unwrap_or_default();
        for &cd in chunks.keys() {
            *global_chunk_holders.entry(cd).or_insert(0) += 1;
        }
        group_chunks.insert(GroupKey::Pin(*pin_id), chunks);
    }
    for (op_uuid, jsid) in &journal_snap_ids {
        // Count unpinned journal-held snapshots as distinct Tier 1 holders so their chunks are
        // accurately accounted as Tier 1 protected!
        let already_pinned = pin_rows.iter().any(|(_, s, _, _)| s == jsid);
        if !already_pinned {
            let chunks = snap_chunks.get(jsid).cloned().unwrap_or_default();
            for &cd in chunks.keys() {
                *global_chunk_holders.entry(cd).or_insert(0) += 1;
            }
            group_chunks.insert(GroupKey::Journal(op_uuid.clone()), chunks);
        }
    }
    for (lp, sids) in &live_ws_snaps {
        let mut ws_chunks: HashMap<ChunkDigest, u64> = HashMap::new();
        for sid in sids {
            if let Some(c) = snap_chunks.get(sid) {
                for (&cd, &len) in c {
                    ws_chunks.insert(cd, len);
                }
            }
        }
        for &cd in ws_chunks.keys() {
            *global_chunk_holders.entry(cd).or_insert(0) += 1;
        }
        group_chunks.insert(GroupKey::Workspace(lp.clone()), ws_chunks);
    }

    let mut tier3_sids: Vec<String> = snap_info
        .keys()
        .filter(|sid| !tier1_snap_set.contains(*sid) && !tier2_snap_set.contains(*sid))
        .cloned()
        .collect();
    tier3_sids.sort();
    for sid in &tier3_sids {
        let chunks = snap_chunks.get(sid).cloned().unwrap_or_default();
        for &cd in chunks.keys() {
            *global_chunk_holders.entry(cd).or_insert(0) += 1;
        }
        group_chunks.insert(GroupKey::Tier3(sid.clone()), chunks);
    }

    let unique_bytes_for = |key: &GroupKey| -> u64 {
        group_chunks
            .get(key)
            .map(|c| {
                c.iter()
                    .filter(|(cd, _)| global_chunk_holders.get(cd).copied().unwrap_or(0) == 1)
                    .map(|(_, &len)| len)
                    .sum()
            })
            .unwrap_or(0)
    };

    // Tier-level physical byte summaries
    let mut t1_chunks: HashMap<ChunkDigest, u64> = HashMap::new();
    for sid in &tier1_snap_set {
        if let Some(c) = snap_chunks.get(sid) {
            t1_chunks.extend(c.iter().map(|(&k, &v)| (k, v)));
        }
    }
    let mut t2_chunks: HashMap<ChunkDigest, u64> = HashMap::new();
    for sid in &tier2_snap_set {
        if let Some(c) = snap_chunks.get(sid) {
            for (&cd, &len) in c {
                if !t1_chunks.contains_key(&cd) {
                    t2_chunks.insert(cd, len);
                }
            }
        }
    }
    let mut t3_chunks: HashMap<ChunkDigest, u64> = HashMap::new();
    for sid in &tier3_sids {
        if let Some(c) = snap_chunks.get(sid) {
            for (&cd, &len) in c {
                if !t1_chunks.contains_key(&cd) && !t2_chunks.contains_key(&cd) {
                    t3_chunks.insert(cd, len);
                }
            }
        }
    }

    let mut tier1_pins: Vec<StatusPinEntry> = pin_rows
        .iter()
        .map(|(pin_id, sid, name, state)| {
            let info = &snap_info[sid];
            StatusPinEntry {
                name: name.clone(),
                snapshot_id: info.snapshot_id.clone(),
                state: state.clone(),
                logical_bytes: info.logical_bytes,
                unique_reclaimable_bytes: unique_bytes_for(&GroupKey::Pin(*pin_id)),
            }
        })
        .collect();
    for (op_uuid, jsid) in &journal_snap_ids {
        if !pin_rows.iter().any(|(_, s, _, _)| s == jsid)
            && let Some(info) = snap_info.get(jsid)
        {
            tier1_pins.push(StatusPinEntry {
                name: Some(format!("<journal:{op_uuid}>")),
                snapshot_id: info.snapshot_id.clone(),
                state: "in_flight".to_owned(),
                logical_bytes: info.logical_bytes,
                unique_reclaimable_bytes: unique_bytes_for(&GroupKey::Journal(op_uuid.clone())),
            });
        }
    }

    let mut tier2_workspaces: Vec<StatusWorkspaceEntry> = live_ws_snaps
        .iter()
        .map(|(lp, sids)| {
            let logical: u64 = sids
                .iter()
                .filter_map(|s| snap_info.get(s))
                .map(|i| i.logical_bytes)
                .sum();
            let state = match verified_lf.unreadable_reasons.get(lp) {
                Some(reason) => WorkspaceLockState::Unreadable {
                    reason: reason.clone(),
                },
                None => WorkspaceLockState::Live,
            };
            StatusWorkspaceEntry {
                lockfile_path: PathBuf::from(lp),
                live: true,
                state,
                artifact_count: sids.len(),
                logical_bytes: logical,
                unique_reclaimable_bytes: unique_bytes_for(&GroupKey::Workspace(lp.clone())),
            }
        })
        .collect();
    for (lp, count) in stale_ws_paths {
        tier2_workspaces.push(StatusWorkspaceEntry {
            lockfile_path: PathBuf::from(lp),
            live: false,
            state: WorkspaceLockState::Stale,
            artifact_count: count,
            logical_bytes: 0,
            unique_reclaimable_bytes: 0,
        });
    }

    let tier3_cache: Vec<StatusTier3Entry> = tier3_sids
        .iter()
        .map(|sid| {
            let info = &snap_info[sid];
            StatusTier3Entry {
                snapshot_id: info.snapshot_id.clone(),
                origin: info.origin.clone(),
                source_summary: info.source_summary.clone(),
                logical_bytes: info.logical_bytes,
                unique_reclaimable_bytes: unique_bytes_for(&GroupKey::Tier3(sid.clone())),
            }
        })
        .collect();

    Ok(StoreStatusReport {
        store_root: paths.root.clone(),
        store_initialized: true,
        total_chunk_count: all_disk_chunks.len(),
        total_physical_chunk_bytes,
        tier1_protected_bytes: t1_chunks.values().sum(),
        tier2_protected_bytes: t2_chunks.values().sum(),
        tier3_evictable_bytes: t3_chunks.values().sum(),
        cache_budget_bytes: cfg.cache_budget_bytes,
        tier1_pins,
        tier2_workspaces,
        tier3_cache,
        unreadable_journals,
    })
}
