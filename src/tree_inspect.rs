use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;

use crate::accounting::UsageFreshness;
use crate::catalog::{
    Catalog, PinRow, ReadOnlyStore, SnapshotRow, StoreOpenState, StorePaths, open_store_readonly,
};
use crate::chunker::{ChunkProfileParams, chunk_file_readonly};
use crate::diag::{InspectionOutcome, LoomWarning, WarningCollector};
use crate::error::{LoomError, Result};
use crate::fs_meta::file_identity_from_handle;
use crate::inspect::{
    ArtifactDriftState, Observation, ObservationSource, ObservationStatus, StoreSummary,
};
use crate::meta::PinState;
use crate::ops::unix_executable_flag;
use crate::recipe::{
    LockedPipeline, LockedSource, LoomConfig, LoomLock, LoomManifest, PortabilityFacts,
    TargetPlatform, WorkspaceLocation, discover_workspace,
};
use crate::wire::{
    ChunkDigest, ChunkMap, FileDigest, MAX_TREE_DEPTH, MapDigest, ParsedRef, RefTarget,
    ResolvedSymlinkTarget, SnapshotId, Tree, TreeDigest, TreeEntry, TreeEntryKind,
    check_directory_portability, parse_ref, resolve_symlink_in_tree, validate_tier_a_name,
    validate_wire_symlink_target,
};

// ============================================================================
// Shared Read-Only Reference Resolution (RFC 0007 §1)
// ============================================================================

#[derive(Debug, Clone)]
pub struct WorkspaceRefContext {
    pub root_dir: PathBuf,
    pub manifest_path: Option<PathBuf>,
    pub lockfile_path: Option<PathBuf>,
    pub artifact_name: String,
    pub drift_state: ArtifactDriftState,
    pub recipe_digest: String,
    pub platforms: Vec<TargetPlatform>,
    pub source: LockedSource,
    pub pipeline: LockedPipeline,
    pub lock_portability: PortabilityFacts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedVia {
    Pin,
    Lock,
    PinAndLock,
    Snapshot,
    TreeDigest,
}

#[derive(Debug, Clone)]
pub enum ResolvedSubpathEntry {
    Directory {
        tree_digest: TreeDigest,
    },
    File {
        name: String,
        executable: bool,
        size: u64,
        file_digest: FileDigest,
    },
    Symlink {
        name: String,
        target: String,
    },
}

#[derive(Debug)]
pub struct ResolvedStoredRef {
    pub input: String,
    pub parsed: ParsedRef,
    pub resolved_via: ResolvedVia,
    pub root_tree_digest: TreeDigest,
    pub snapshot: Option<SnapshotRow>,
    pub cached: bool,
    pub workspace: Option<WorkspaceRefContext>,
    pub matched_pin_name: Option<String>,
}

fn find_registered_lockfile_snapshot_ro(
    cat: &Catalog,
    lockfile_path: &Path,
    artifact_name: &str,
) -> Result<Option<SnapshotRow>> {
    let lock_str = lockfile_path.to_string_lossy();
    let sid_str: Option<String> = cat
        .conn()
        .query_row(
            "SELECT snapshot_id FROM lockfile_roots WHERE lockfile_path = ?1 AND artifact_name = ?2",
            params![lock_str.as_ref(), artifact_name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
    match sid_str {
        Some(s) => {
            let sid = SnapshotId::parse(&s)?;
            cat.get_snapshot(&sid)
        }
        None => Ok(None),
    }
}

fn find_snapshot_usage_ro(cat: &Catalog, snapshot_id: &str) -> Result<UsageFreshness> {
    let ts: Option<i64> = cat
        .conn()
        .query_row(
            "SELECT last_used_at FROM usage WHERE snapshot_id = ?1",
            params![snapshot_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
    Ok(match ts {
        Some(last_used_at) => UsageFreshness::Recorded { last_used_at },
        None => UsageFreshness::NeverRecorded,
    })
}

struct WorkspaceLockResolution {
    tree_digest: TreeDigest,
    snapshot: Option<SnapshotRow>,
    cached: bool,
    context: WorkspaceRefContext,
}

fn resolve_workspace_lock_artifact(
    ws: &WorkspaceLocation,
    artifact_name: &str,
    cat: Option<&Catalog>,
) -> Result<Option<WorkspaceLockResolution>> {
    let lockfile = match ws.lockfile_path.as_deref() {
        Some(lp) => Some(LoomLock::load(lp)?),
        None => None,
    };

    let Some(lock) = lockfile else {
        return Ok(None);
    };
    let Some(locked) = lock.find(artifact_name) else {
        return Ok(None);
    };

    // If `loom.toml` is temporarily broken mid-edit, degrade gracefully to `LockfileOnly`
    // rather than blocking resolution of valid `loom.lock` entries or unrelated Tier 1 pins.
    let manifest = ws
        .manifest_path
        .as_deref()
        .and_then(|mp| LoomManifest::load(mp, false).ok());

    let td = TreeDigest::parse_canonical(&locked.output.tree_digest)?;
    let lockfile_path = ws.lockfile_path.clone();

    let (snapshot, cached, registered) = if let Some(cat) = cat {
        let reg_snap = if let Some(ref lp) = lockfile_path {
            find_registered_lockfile_snapshot_ro(cat, lp, artifact_name)?
                .filter(|s| s.root_tree_digest == td)
        } else {
            None
        };
        let registered = reg_snap.is_some();
        let snap = if reg_snap.is_some() {
            reg_snap
        } else {
            cat.find_snapshot_for_tree(td)?
        };
        let cached = snap.is_some() || cat.get_tree(td)?.is_some();
        (snap, cached, registered)
    } else {
        (None, false, false)
    };

    let drift_state = match &manifest {
        Some(m) => match m.artifacts.get(artifact_name) {
            Some(recipe) => {
                if recipe.recipe_digest != locked.recipe_digest {
                    ArtifactDriftState::LockfileDrifted
                } else if !cached {
                    ArtifactDriftState::NotCached
                } else if !registered {
                    ArtifactDriftState::Unregistered
                } else {
                    ArtifactDriftState::Synced
                }
            }
            None => ArtifactDriftState::StaleInLockfile,
        },
        None => ArtifactDriftState::LockfileOnly,
    };

    let ctx = WorkspaceRefContext {
        root_dir: ws.root_dir.clone(),
        manifest_path: ws.manifest_path.clone(),
        lockfile_path,
        artifact_name: artifact_name.to_owned(),
        drift_state,
        recipe_digest: locked.recipe_digest.clone(),
        platforms: locked.platforms.clone(),
        source: locked.source.clone(),
        pipeline: locked.pipeline.clone(),
        lock_portability: locked.portability.clone(),
    };
    Ok(Some(WorkspaceLockResolution {
        tree_digest: td,
        snapshot,
        cached,
        context: ctx,
    }))
}

fn open_ro_context(
    paths: &StorePaths,
) -> Result<(StoreOpenState, StoreSummary, u64)> {
    let cfg = LoomConfig::load_for_store(&paths.root)?;
    let state = open_store_readonly(paths)?;
    let summary = StoreSummary::from_open_state(paths, &state, cfg.cache_budget_bytes);
    Ok((state, summary, cfg.cache_budget_bytes))
}

fn require_ready_store<'a>(
    paths: &StorePaths,
    state: &'a StoreOpenState,
    missing_label: &str,
) -> Result<&'a ReadOnlyStore> {
    match state {
        StoreOpenState::Ready(ro) => Ok(ro),
        StoreOpenState::Absent => Err(LoomError::NotFound(missing_label.to_owned())),
        other => Err(other
            .into_error(paths)
            .unwrap_or_else(|| LoomError::NotFound(missing_label.to_owned()))),
    }
}

/// Strictly read-only `<ref>[:<subpath>]` resolver (RFC 0007 §1).
///
/// Never creates store files, never writes `lockfile_roots` or `usage`, never initiates
/// network I/O, and never inspects unrelated `lockfile_roots` outside the active workspace.
pub fn resolve_ref_readonly(
    paths: &StorePaths,
    state: &StoreOpenState,
    raw_ref: &str,
    manifest_override: Option<&Path>,
    start_dir: &Path,
) -> Result<ResolvedStoredRef> {
    let parsed = parse_ref(raw_ref)?;

    // Reject incomplete/incompatible stores upfront even for `lock:<name>` per RFC 0007 §6 table.
    match state {
        StoreOpenState::Ready(_) | StoreOpenState::Absent => {}
        other => {
            if let Some(err) = other.into_error(paths) {
                return Err(err);
            }
        }
    }

    let cat_opt: Option<&Catalog> = match state {
        StoreOpenState::Ready(ro) => Some(&ro.catalog),
        _ => None,
    };

    match &parsed.target {
        RefTarget::Pin(name) => {
            let ro = require_ready_store(paths, state, raw_ref)?;
            let pin = ro
                .catalog
                .get_active_pin_by_name(name)?
                .ok_or_else(|| LoomError::NotFound(format!("pin:{name}")))?;
            let snap = ro
                .catalog
                .get_snapshot(&pin.snapshot_id)?
                .ok_or_else(|| LoomError::NotFound(pin.snapshot_id.to_string()))?;
            Ok(ResolvedStoredRef {
                input: raw_ref.to_owned(),
                root_tree_digest: snap.root_tree_digest,
                snapshot: Some(snap),
                cached: true,
                resolved_via: ResolvedVia::Pin,
                workspace: None,
                matched_pin_name: Some(name.clone()),
                parsed,
            })
        }
        RefTarget::Lock(name) => {
            let ws = discover_workspace(manifest_override, start_dir)?.ok_or_else(|| {
                LoomError::NotFound(format!(
                    "lock:{name} (no `loom.toml` or `loom.lock` found in enclosing workspace)"
                ))
            })?;
            let WorkspaceLockResolution {
                tree_digest: td,
                snapshot: snap,
                cached,
                context: ctx,
            } = resolve_workspace_lock_artifact(&ws, name, cat_opt)?
                .ok_or_else(|| LoomError::NotFound(format!("lock:{name}")))?;
            Ok(ResolvedStoredRef {
                input: raw_ref.to_owned(),
                root_tree_digest: td,
                snapshot: snap,
                cached,
                resolved_via: ResolvedVia::Lock,
                workspace: Some(ctx),
                matched_pin_name: None,
                parsed,
            })
        }
        RefTarget::Snapshot(sid) => {
            let ro = require_ready_store(paths, state, raw_ref)?;
            let snap = ro
                .catalog
                .get_snapshot(sid)?
                .ok_or_else(|| LoomError::NotFound(sid.to_string()))?;
            Ok(ResolvedStoredRef {
                input: raw_ref.to_owned(),
                root_tree_digest: snap.root_tree_digest,
                snapshot: Some(snap),
                cached: true,
                resolved_via: ResolvedVia::Snapshot,
                workspace: None,
                matched_pin_name: None,
                parsed,
            })
        }
        RefTarget::DigestPrefix(hex) => {
            let ro = require_ready_store(paths, state, raw_ref)?;
            let matches = ro.catalog.find_trees_by_hex_prefix(hex)?;
            match matches.len() {
                0 => Err(LoomError::NotFound(format!("blake3:{hex}"))),
                1 => {
                    let td = matches[0];
                    let snap = ro.catalog.find_snapshot_for_tree(td)?;
                    Ok(ResolvedStoredRef {
                        input: raw_ref.to_owned(),
                        root_tree_digest: td,
                        snapshot: snap,
                        cached: true,
                        resolved_via: ResolvedVia::TreeDigest,
                        workspace: None,
                        matched_pin_name: None,
                        parsed,
                    })
                }
                n => Err(LoomError::InvalidRef {
                    input: raw_ref.to_owned(),
                    reason: format!("ambiguous digest prefix `blake3:{hex}` matches {n} trees"),
                }),
            }
        }
        RefTarget::Unprefixed(name) => {
            if let Some(mp) = manifest_override {
                let ws = discover_workspace(Some(mp), start_dir)?.ok_or_else(|| {
                    LoomError::NotFound(format!("lock:{name}"))
                })?;
                let WorkspaceLockResolution {
                    tree_digest: td,
                    snapshot: snap,
                    cached,
                    context: ctx,
                } = resolve_workspace_lock_artifact(&ws, name, cat_opt)?
                    .ok_or_else(|| LoomError::NotFound(format!("lock:{name}")))?;
                return Ok(ResolvedStoredRef {
                    input: raw_ref.to_owned(),
                    root_tree_digest: td,
                    snapshot: snap,
                    cached,
                    resolved_via: ResolvedVia::Lock,
                    workspace: Some(ctx),
                    matched_pin_name: None,
                    parsed,
                });
            }

            let pin_match: Option<SnapshotRow> = if let Some(cat) = cat_opt {
                if let Some(pin) = cat.get_active_pin_by_name(name)? {
                    cat.get_snapshot(&pin.snapshot_id)?
                } else {
                    None
                }
            } else {
                None
            };

            let ws_match = match discover_workspace(None, start_dir)? {
                Some(ws) => resolve_workspace_lock_artifact(&ws, name, cat_opt)?,
                None => None,
            };

            match (pin_match, ws_match) {
                (
                    Some(ps),
                    Some(WorkspaceLockResolution {
                        tree_digest: lock_td,
                        context: ctx,
                        ..
                    }),
                ) => {
                    if ps.root_tree_digest != lock_td {
                        return Err(LoomError::AmbiguousRef { name: name.clone() });
                    }
                    Ok(ResolvedStoredRef {
                        input: raw_ref.to_owned(),
                        root_tree_digest: ps.root_tree_digest,
                        snapshot: Some(ps),
                        cached: true,
                        resolved_via: ResolvedVia::PinAndLock,
                        workspace: Some(ctx),
                        matched_pin_name: Some(name.clone()),
                        parsed,
                    })
                }
                (Some(ps), None) => Ok(ResolvedStoredRef {
                    input: raw_ref.to_owned(),
                    root_tree_digest: ps.root_tree_digest,
                    snapshot: Some(ps),
                    cached: true,
                    resolved_via: ResolvedVia::Pin,
                    workspace: None,
                    matched_pin_name: Some(name.clone()),
                    parsed,
                }),
                (
                    None,
                    Some(WorkspaceLockResolution {
                        tree_digest: lock_td,
                        snapshot: snap,
                        cached,
                        context: ctx,
                    }),
                ) => Ok(ResolvedStoredRef {
                    input: raw_ref.to_owned(),
                    root_tree_digest: lock_td,
                    snapshot: snap,
                    cached,
                    resolved_via: ResolvedVia::Lock,
                    workspace: Some(ctx),
                    matched_pin_name: None,
                    parsed,
                }),
                (None, None) => {
                    if name.len() >= 8 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
                        let ro = require_ready_store(paths, state, raw_ref)?;
                        let lower = name.to_ascii_lowercase();
                        let matches = ro.catalog.find_trees_by_hex_prefix(&lower)?;
                        if matches.len() == 1 {
                            let td = matches[0];
                            let snap = ro.catalog.find_snapshot_for_tree(td)?;
                            return Ok(ResolvedStoredRef {
                                input: raw_ref.to_owned(),
                                root_tree_digest: td,
                                snapshot: snap,
                                cached: true,
                                resolved_via: ResolvedVia::TreeDigest,
                                workspace: None,
                                matched_pin_name: None,
                                parsed,
                            });
                        } else if matches.len() > 1 {
                            return Err(LoomError::InvalidRef {
                                input: raw_ref.to_owned(),
                                reason: format!(
                                    "ambiguous digest prefix `{name}` matches {} trees",
                                    matches.len()
                                ),
                            });
                        }
                    }
                    Err(LoomError::NotFound(raw_ref.to_owned()))
                }
            }
        }
    }
}

/// Resolve a normalized subpath strictly read-only, decoding only `Tree` objects along the path.
pub fn resolve_subpath_readonly(
    cat: &Catalog,
    root_digest: TreeDigest,
    subpath: &[String],
) -> Result<ResolvedSubpathEntry> {
    if subpath.is_empty() {
        return Ok(ResolvedSubpathEntry::Directory {
            tree_digest: root_digest,
        });
    }
    let mut cur_digest = root_digest;
    for (idx, seg) in subpath.iter().enumerate() {
        let tree = cat
            .get_tree(cur_digest)?
            .ok_or_else(|| LoomError::CatalogIntegrity(format!("missing Tree object {}", cur_digest.to_canonical())))?;
        let entry = tree
            .find_entry(seg)
            .ok_or_else(|| LoomError::NotFound(subpath[..=idx].join("/")))?;
        let is_last = idx + 1 == subpath.len();
        match &entry.kind {
            TreeEntryKind::Directory { tree_digest } => {
                if is_last {
                    return Ok(ResolvedSubpathEntry::Directory {
                        tree_digest: *tree_digest,
                    });
                }
                cur_digest = *tree_digest;
            }
            TreeEntryKind::File {
                executable,
                size,
                file_digest,
            } => {
                if is_last {
                    return Ok(ResolvedSubpathEntry::File {
                        name: entry.name.clone(),
                        executable: *executable,
                        size: *size,
                        file_digest: *file_digest,
                    });
                }
                return Err(LoomError::Projection {
                    path: subpath.join("/"),
                    reason: format!("`{}` is a file, not a directory", subpath[..=idx].join("/")),
                });
            }
            TreeEntryKind::Symlink { target } => {
                if is_last {
                    return Ok(ResolvedSubpathEntry::Symlink {
                        name: entry.name.clone(),
                        target: target.clone(),
                    });
                }
                return Err(LoomError::Projection {
                    path: subpath.join("/"),
                    reason: format!(
                        "`{}` is a symlink, not a directory",
                        subpath[..=idx].join("/")
                    ),
                });
            }
        }
    }
    unreachable!()
}

fn require_cached_catalog<'a>(
    paths: &StorePaths,
    state: &'a StoreOpenState,
    resolved: &ResolvedStoredRef,
) -> Result<&'a Catalog> {
    if !resolved.cached {
        if let Some(ref ws) = resolved.workspace {
            return Err(LoomError::NotCached {
                artifact: ws.artifact_name.clone(),
            });
        }
        return Err(LoomError::NotFound(resolved.input.clone()));
    }
    match state {
        StoreOpenState::Ready(ro) => Ok(&ro.catalog),
        other => Err(other
            .into_error(paths)
            .unwrap_or_else(|| LoomError::NotFound(resolved.input.clone()))),
    }
}

fn lookup_file_chunk_map_ro(
    cat: &Catalog,
    snapshot_id: Option<&SnapshotId>,
    file_digest: FileDigest,
) -> Result<(MapDigest, ChunkMap)> {
    let map_digest = if let Some(sid) = snapshot_id {
        match cat.lookup_snapshot_map(sid, file_digest)? {
            Some(md) => Some(md),
            None => cat.lookup_chunk_map_any_profile(file_digest)?,
        }
    } else {
        cat.lookup_chunk_map_any_profile(file_digest)?
    };
    let Some(md) = map_digest else {
        return Err(LoomError::CatalogIntegrity(format!(
            "missing ChunkMap index entry for non-empty file {}",
            file_digest.to_canonical()
        )));
    };
    let cm = cat.get_chunk_map(md)?.ok_or_else(|| {
        LoomError::CatalogIntegrity(format!(
            "missing ChunkMap object {} for file {}",
            md.to_canonical(),
            file_digest.to_canonical()
        ))
    })?;
    Ok((md, cm))
}

// ============================================================================
// `loom inspect` (RFC 0007 §2)
// ============================================================================

#[derive(Debug, Clone, Default)]
pub struct InspectOptions {
    pub manifest_path: Option<PathBuf>,
    pub start_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectIdentity {
    pub input: String,
    pub resolved_via: ResolvedVia,
    pub tree_digest: String,
    pub snapshot_id: Option<String>,
    pub origin: Option<String>,
    pub created_at: Option<i64>,
    pub source_summary: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectPinInfo {
    pub pin_id: i64,
    pub name: Option<String>,
    pub state: &'static str,
    pub pinned_at: i64,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectWorkspaceProvenance {
    pub root_dir: String,
    pub manifest_path: Option<String>,
    pub lockfile_path: Option<String>,
    pub artifact_name: String,
    pub drift_state: ArtifactDriftState,
    pub recipe_digest: String,
    pub platforms: Vec<TargetPlatform>,
    pub source: LockedSource,
    pub pipeline: LockedPipeline,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct TreeCounts {
    pub directories: u64,
    pub files: u64,
    pub executable_files: u64,
    pub empty_files: u64,
    pub symlinks: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectFileDetail {
    pub name: String,
    pub executable: bool,
    pub size: u64,
    pub file_digest: String,
    pub map_digest: Option<String>,
    pub profile_id: Option<u32>,
    pub chunk_count: usize,
    pub distinct_chunk_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectSymlinkDetail {
    pub name: String,
    pub target: String,
    pub resolved_in_tree: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArtifactInspectReport {
    pub store: StoreSummary,
    pub target_kind: &'static str,
    pub subpath: Option<String>,
    pub subtree_digest: Option<String>,
    pub identity: InspectIdentity,
    pub cached: Observation<bool>,
    pub pins: Vec<InspectPinInfo>,
    pub usage: UsageFreshness,
    pub workspace: Option<InspectWorkspaceProvenance>,
    pub portability: Observation<PortabilityFacts>,
    pub counts: Observation<TreeCounts>,
    pub logical_bytes: Observation<u64>,
    pub distinct_chunk_bytes: Observation<u64>,
    pub chunk_profiles: Vec<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<InspectFileDetail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symlink: Option<InspectSymlinkDetail>,
}

struct SubtreeStats {
    counts: TreeCounts,
    logical_bytes: u64,
    distinct_chunk_bytes: u64,
    chunk_profiles: Vec<u32>,
    portability: PortabilityFacts,
}

fn compute_subtree_stats(
    cat: &Catalog,
    subtree_digest: TreeDigest,
    snapshot_id: Option<&SnapshotId>,
) -> Result<SubtreeStats> {
    struct WalkAcc {
        counts: TreeCounts,
        logical_bytes: u64,
        portability: PortabilityFacts,
        file_digests: HashSet<FileDigest>,
        tree_cache: HashMap<TreeDigest, Tree>,
    }

    fn walk(
        cat: &Catalog,
        digest: TreeDigest,
        depth: usize,
        acc: &mut WalkAcc,
    ) -> Result<()> {
        if depth > MAX_TREE_DEPTH {
            return Err(LoomError::Wire(format!(
                "Tree nesting depth exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
            )));
        }
        let tree = if let Some(t) = acc.tree_cache.get(&digest) {
            t.clone()
        } else {
            let t = cat.get_tree(digest)?.ok_or_else(|| {
                LoomError::CatalogIntegrity(format!(
                    "missing Tree object {}",
                    digest.to_canonical()
                ))
            })?;
            acc.tree_cache.insert(digest, t.clone());
            t
        };

        let dp = check_directory_portability(&tree.entries);
        if !dp.windows_incompatible.is_empty() {
            acc.portability.windows_invalid_names = true;
        }
        if !dp.case_collisions.is_empty() {
            acc.portability.case_collisions = true;
        }
        if !dp.unicode_norm_collisions.is_empty() || !dp.case_and_norm_collisions.is_empty() {
            acc.portability.unicode_normalization_collisions = true;
        }

        for entry in &tree.entries {
            match &entry.kind {
                TreeEntryKind::Directory { tree_digest } => {
                    acc.counts.directories += 1;
                    walk(cat, *tree_digest, depth + 1, acc)?;
                }
                TreeEntryKind::File {
                    executable,
                    size,
                    file_digest,
                } => {
                    acc.counts.files += 1;
                    if *executable {
                        acc.counts.executable_files += 1;
                    }
                    if *size == 0 {
                        acc.counts.empty_files += 1;
                    } else {
                        acc.logical_bytes = acc.logical_bytes.saturating_add(*size);
                        acc.file_digests.insert(*file_digest);
                    }
                }
                TreeEntryKind::Symlink { .. } => {
                    acc.counts.symlinks += 1;
                    acc.portability.has_symlinks = true;
                }
            }
        }
        Ok(())
    }

    let mut acc = WalkAcc {
        counts: TreeCounts::default(),
        logical_bytes: 0,
        portability: PortabilityFacts::default(),
        file_digests: HashSet::new(),
        tree_cache: HashMap::new(),
    };
    walk(cat, subtree_digest, 0, &mut acc)?;

    let mut distinct_chunks: HashMap<ChunkDigest, u64> = HashMap::new();
    let mut profiles: BTreeSet<u32> = BTreeSet::new();
    for fd in acc.file_digests {
        let (_md, cm) = lookup_file_chunk_map_ro(cat, snapshot_id, fd)?;
        profiles.insert(cm.profile_id);
        for c in cm.chunks {
            distinct_chunks.insert(c.chunk_digest, u64::from(c.length));
        }
    }

    let distinct_chunk_bytes = distinct_chunks.values().copied().sum();
    Ok(SubtreeStats {
        counts: acc.counts,
        logical_bytes: acc.logical_bytes,
        distinct_chunk_bytes,
        chunk_profiles: profiles.into_iter().collect(),
        portability: acc.portability,
    })
}

fn collect_pins_for_inspect(
    cat: &Catalog,
    snapshot_id: &SnapshotId,
    include_reserved: bool,
) -> Result<Vec<InspectPinInfo>> {
    let rows: Vec<PinRow> = cat.list_pins_for_snapshot(snapshot_id)?;
    let mut out = Vec::new();
    for p in rows {
        if p.state == PinState::Reserved && !include_reserved {
            continue;
        }
        out.push(InspectPinInfo {
            pin_id: p.pin_id,
            name: p.name,
            state: match p.state {
                PinState::Active => "active",
                PinState::Reserved => "reserved",
            },
            pinned_at: p.pinned_at,
            reason: p.reason,
        });
    }
    Ok(out)
}

fn format_portability_diff(cached: &PortabilityFacts, locked: &PortabilityFacts) -> Option<String> {
    let mut diffs = Vec::new();
    if cached.windows_invalid_names != locked.windows_invalid_names {
        diffs.push(format!(
            "windows_invalid_names (cached={}, lock={})",
            cached.windows_invalid_names, locked.windows_invalid_names
        ));
    }
    if cached.case_collisions != locked.case_collisions {
        diffs.push(format!(
            "case_collisions (cached={}, lock={})",
            cached.case_collisions, locked.case_collisions
        ));
    }
    if cached.unicode_normalization_collisions != locked.unicode_normalization_collisions {
        diffs.push(format!(
            "unicode_normalization_collisions (cached={}, lock={})",
            cached.unicode_normalization_collisions, locked.unicode_normalization_collisions
        ));
    }
    if cached.has_symlinks != locked.has_symlinks {
        diffs.push(format!(
            "has_symlinks (cached={}, lock={})",
            cached.has_symlinks, locked.has_symlinks
        ));
    }
    if diffs.is_empty() {
        None
    } else {
        Some(diffs.join(", "))
    }
}

pub fn inspect_artifact(
    paths: &StorePaths,
    raw_ref: &str,
    opts: &InspectOptions,
    warnings: &WarningCollector,
) -> Result<InspectionOutcome<ArtifactInspectReport>> {
    let start_dir = match &opts.start_dir {
        Some(d) => d.clone(),
        None => std::env::current_dir()?,
    };
    let (state, store_summary, _) = open_ro_context(paths)?;
    let resolved = resolve_ref_readonly(
        paths,
        &state,
        raw_ref,
        opts.manifest_path.as_deref(),
        &start_dir,
    )?;

    let identity = InspectIdentity {
        input: resolved.input.clone(),
        resolved_via: resolved.resolved_via,
        tree_digest: resolved.root_tree_digest.to_canonical(),
        snapshot_id: resolved
            .snapshot
            .as_ref()
            .map(|s| s.snapshot_id.to_string()),
        origin: resolved.snapshot.as_ref().map(|s| s.origin.clone()),
        created_at: resolved.snapshot.as_ref().map(|s| s.created_at),
        source_summary: resolved
            .snapshot
            .as_ref()
            .and_then(|s| s.source_summary.clone()),
    };

    let workspace = resolved.workspace.as_ref().map(|w| InspectWorkspaceProvenance {
        root_dir: w.root_dir.to_string_lossy().into_owned(),
        manifest_path: w
            .manifest_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        lockfile_path: w
            .lockfile_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        artifact_name: w.artifact_name.clone(),
        drift_state: w.drift_state,
        recipe_digest: w.recipe_digest.clone(),
        platforms: w.platforms.clone(),
        source: w.source.clone(),
        pipeline: w.pipeline.clone(),
    });

    // Uncached root `lock:<name>` succeeds gracefully with partial metadata (RFC 0007 §2).
    if !resolved.cached {
        if !resolved.parsed.subpath.is_empty() {
            if let Some(ref ws) = resolved.workspace {
                return Err(LoomError::NotCached {
                    artifact: ws.artifact_name.clone(),
                });
            }
            return Err(LoomError::NotFound(raw_ref.to_owned()));
        }
        let portability = match &resolved.workspace {
            Some(ws) => Observation::observed(ws.lock_portability.clone(), ObservationSource::Lockfile),
            None => Observation::skipped("artifact tree is not cached in local store"),
        };
        let reason = "artifact tree is not cached in local store; run `loom fetch` to populate";
        return Ok(InspectionOutcome::new(
            ArtifactInspectReport {
                store: store_summary,
                target_kind: "directory",
                subpath: None,
                subtree_digest: None,
                identity,
                cached: Observation::observed(false, ObservationSource::CatalogIndex),
                pins: Vec::new(),
                usage: UsageFreshness::NeverRecorded,
                workspace,
                portability,
                counts: Observation::skipped(reason),
                logical_bytes: Observation::skipped(reason),
                distinct_chunk_bytes: Observation::skipped(reason),
                chunk_profiles: Vec::new(),
                file: None,
                symlink: None,
            },
            warnings.drain_sorted(),
        ));
    }

    let cat = require_cached_catalog(paths, &state, &resolved)?;
    let include_reserved = matches!(resolved.parsed.target, RefTarget::Snapshot(_));
    let (pins, usage) = match &resolved.snapshot {
        Some(snap) => (
            collect_pins_for_inspect(cat, &snap.snapshot_id, include_reserved)?,
            find_snapshot_usage_ro(cat, snap.snapshot_id.as_str())?,
        ),
        None => (Vec::new(), UsageFreshness::NeverRecorded),
    };
    let snap_id_ref = resolved.snapshot.as_ref().map(|s| &s.snapshot_id);

    if resolved.parsed.subpath.is_empty() {
        let stats = compute_subtree_stats(cat, resolved.root_tree_digest, snap_id_ref)?;
        if let Some(ref ws) = resolved.workspace
            && let Some(detail) = format_portability_diff(&stats.portability, &ws.lock_portability)
        {
            warnings.push(LoomWarning::PortabilityFactsMismatch {
                artifact: ws.artifact_name.clone(),
                detail,
            });
        }
        return Ok(InspectionOutcome::new(
            ArtifactInspectReport {
                store: store_summary,
                target_kind: "directory",
                subpath: None,
                subtree_digest: None,
                identity,
                cached: Observation::observed(true, ObservationSource::CatalogIndex),
                pins,
                usage,
                workspace,
                portability: Observation::observed(stats.portability, ObservationSource::CatalogIndex),
                counts: Observation::observed(stats.counts, ObservationSource::CatalogIndex),
                logical_bytes: Observation::observed(
                    stats.logical_bytes,
                    ObservationSource::CatalogIndex,
                ),
                distinct_chunk_bytes: Observation::observed(
                    stats.distinct_chunk_bytes,
                    ObservationSource::CatalogIndex,
                ),
                chunk_profiles: stats.chunk_profiles,
                file: None,
                symlink: None,
            },
            warnings.drain_sorted(),
        ));
    }

    let subpath_str = resolved.parsed.subpath.join("/");
    let entry = resolve_subpath_readonly(cat, resolved.root_tree_digest, &resolved.parsed.subpath)?;
    match entry {
        ResolvedSubpathEntry::Directory { tree_digest } => {
            let stats = compute_subtree_stats(cat, tree_digest, snap_id_ref)?;
            Ok(InspectionOutcome::new(
                ArtifactInspectReport {
                    store: store_summary,
                    target_kind: "directory",
                    subpath: Some(subpath_str),
                    subtree_digest: Some(tree_digest.to_canonical()),
                    identity,
                    cached: Observation::observed(true, ObservationSource::CatalogIndex),
                    pins,
                    usage,
                    workspace,
                    portability: Observation::observed(
                        stats.portability,
                        ObservationSource::CatalogIndex,
                    ),
                    counts: Observation::observed(stats.counts, ObservationSource::CatalogIndex),
                    logical_bytes: Observation::observed(
                        stats.logical_bytes,
                        ObservationSource::CatalogIndex,
                    ),
                    distinct_chunk_bytes: Observation::observed(
                        stats.distinct_chunk_bytes,
                        ObservationSource::CatalogIndex,
                    ),
                    chunk_profiles: stats.chunk_profiles,
                    file: None,
                    symlink: None,
                },
                warnings.drain_sorted(),
            ))
        }
        ResolvedSubpathEntry::File {
            name,
            executable,
            size,
            file_digest,
        } => {
            let (map_digest, profile_id, chunk_count, distinct_bytes, profiles) = if size == 0 {
                (None, None, 0usize, 0u64, Vec::new())
            } else {
                let (md, cm) = lookup_file_chunk_map_ro(cat, snap_id_ref, file_digest)?;
                let mut distinct: HashMap<ChunkDigest, u64> = HashMap::new();
                for c in &cm.chunks {
                    distinct.insert(c.chunk_digest, u64::from(c.length));
                }
                let sum: u64 = distinct.values().copied().sum();
                (
                    Some(md.to_canonical()),
                    Some(cm.profile_id),
                    cm.chunks.len(),
                    sum,
                    vec![cm.profile_id],
                )
            };
            let counts = TreeCounts {
                directories: 0,
                files: 1,
                executable_files: u64::from(executable),
                empty_files: u64::from(size == 0),
                symlinks: 0,
            };
            Ok(InspectionOutcome::new(
                ArtifactInspectReport {
                    store: store_summary,
                    target_kind: "file",
                    subpath: Some(subpath_str),
                    subtree_digest: None,
                    identity,
                    cached: Observation::observed(true, ObservationSource::CatalogIndex),
                    pins,
                    usage,
                    workspace,
                    portability: Observation::skipped("portability facts apply to directories"),
                    counts: Observation::observed(counts, ObservationSource::CatalogIndex),
                    logical_bytes: Observation::observed(size, ObservationSource::CatalogIndex),
                    distinct_chunk_bytes: Observation::observed(
                        distinct_bytes,
                        ObservationSource::CatalogIndex,
                    ),
                    chunk_profiles: profiles,
                    file: Some(InspectFileDetail {
                        name,
                        executable,
                        size,
                        file_digest: file_digest.to_canonical(),
                        map_digest,
                        profile_id,
                        chunk_count,
                        distinct_chunk_bytes: distinct_bytes,
                    }),
                    symlink: None,
                },
                warnings.drain_sorted(),
            ))
        }
        ResolvedSubpathEntry::Symlink { name, target } => {
            let parent_dir = &resolved.parsed.subpath[..resolved.parsed.subpath.len() - 1];
            let mut cache: HashMap<TreeDigest, Tree> = HashMap::new();
            let resolved_kind = match resolve_symlink_in_tree(
                resolved.root_tree_digest,
                parent_dir,
                &resolved.parsed.subpath,
                &target,
                &mut cache,
                &mut |td| {
                    cat.get_tree(td)?.ok_or_else(|| {
                        LoomError::CatalogIntegrity(format!(
                            "missing Tree object {}",
                            td.to_canonical()
                        ))
                    })
                },
            )? {
                ResolvedSymlinkTarget::Directory => "directory",
                ResolvedSymlinkTarget::File => "file",
                ResolvedSymlinkTarget::DanglingInsideRoot => "dangling_inside_root",
            };
            let counts = TreeCounts {
                directories: 0,
                files: 0,
                executable_files: 0,
                empty_files: 0,
                symlinks: 1,
            };
            Ok(InspectionOutcome::new(
                ArtifactInspectReport {
                    store: store_summary,
                    target_kind: "symlink",
                    subpath: Some(subpath_str),
                    subtree_digest: None,
                    identity,
                    cached: Observation::observed(true, ObservationSource::CatalogIndex),
                    pins,
                    usage,
                    workspace,
                    portability: Observation::skipped("portability facts apply to directories"),
                    counts: Observation::observed(counts, ObservationSource::CatalogIndex),
                    logical_bytes: Observation::observed(0, ObservationSource::CatalogIndex),
                    distinct_chunk_bytes: Observation::observed(0, ObservationSource::CatalogIndex),
                    chunk_profiles: Vec::new(),
                    file: None,
                    symlink: Some(InspectSymlinkDetail {
                        name,
                        target,
                        resolved_in_tree: resolved_kind,
                    }),
                },
                warnings.drain_sorted(),
            ))
        }
    }
}

// ============================================================================
// `loom ls` (RFC 0007 §3)
// ============================================================================

#[derive(Debug, Clone, Default)]
pub struct LsOptions {
    pub recursive: bool,
    pub max_depth: Option<usize>,
    pub manifest_path: Option<PathBuf>,
    pub start_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LsEntry {
    pub path: String,
    pub name: String,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tree_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LsReport {
    pub store: StoreSummary,
    pub input: String,
    pub tree_digest: String,
    pub snapshot_id: Option<String>,
    pub subpath: Option<String>,
    pub target_kind: &'static str,
    pub recursive: bool,
    pub max_depth: Option<usize>,
    pub entries: Vec<LsEntry>,
}

pub fn inspect_ls(
    paths: &StorePaths,
    raw_ref: &str,
    opts: &LsOptions,
    warnings: &WarningCollector,
) -> Result<InspectionOutcome<LsReport>> {
    if opts.max_depth == Some(0) {
        return Err(LoomError::InvalidRef {
            input: "--max-depth 0".to_owned(),
            reason: "`--max-depth` must be at least 1".to_owned(),
        });
    }
    let start_dir = match &opts.start_dir {
        Some(d) => d.clone(),
        None => std::env::current_dir()?,
    };
    let (state, store_summary, _) = open_ro_context(paths)?;
    let resolved = resolve_ref_readonly(
        paths,
        &state,
        raw_ref,
        opts.manifest_path.as_deref(),
        &start_dir,
    )?;
    let cat = require_cached_catalog(paths, &state, &resolved)?;

    let effective_max_depth = match (opts.recursive, opts.max_depth) {
        (_, Some(n)) => n,
        (true, None) => MAX_TREE_DEPTH,
        (false, None) => 1,
    };
    let is_recursive = opts.recursive || opts.max_depth.is_some_and(|n| n > 1);
    let subpath_opt = (!resolved.parsed.subpath.is_empty()).then(|| resolved.parsed.subpath.join("/"));

    let target = resolve_subpath_readonly(cat, resolved.root_tree_digest, &resolved.parsed.subpath)?;
    let mut entries = Vec::new();
    let target_kind = match target {
        ResolvedSubpathEntry::Directory { tree_digest } => {
            fn walk_ls(
                cat: &Catalog,
                digest: TreeDigest,
                prefix: &str,
                current_depth: usize,
                max_depth: usize,
                out: &mut Vec<LsEntry>,
            ) -> Result<()> {
                if current_depth > MAX_TREE_DEPTH {
                    return Err(LoomError::Wire(format!(
                        "Tree nesting depth exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
                    )));
                }
                let tree = cat.get_tree(digest)?.ok_or_else(|| {
                    LoomError::CatalogIntegrity(format!(
                        "missing Tree object {}",
                        digest.to_canonical()
                    ))
                })?;
                for entry in &tree.entries {
                    let rel_path = if prefix.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{prefix}/{}", entry.name)
                    };
                    match &entry.kind {
                        TreeEntryKind::Directory { tree_digest: child } => {
                            out.push(LsEntry {
                                path: rel_path.clone(),
                                name: entry.name.clone(),
                                kind: "dir",
                                tree_digest: Some(child.to_canonical()),
                                executable: None,
                                size: None,
                                file_digest: None,
                                target: None,
                            });
                            if current_depth < max_depth {
                                walk_ls(cat, *child, &rel_path, current_depth + 1, max_depth, out)?;
                            }
                        }
                        TreeEntryKind::File {
                            executable,
                            size,
                            file_digest,
                        } => {
                            out.push(LsEntry {
                                path: rel_path,
                                name: entry.name.clone(),
                                kind: "file",
                                tree_digest: None,
                                executable: Some(*executable),
                                size: Some(*size),
                                file_digest: Some(file_digest.to_canonical()),
                                target: None,
                            });
                        }
                        TreeEntryKind::Symlink { target } => {
                            out.push(LsEntry {
                                path: rel_path,
                                name: entry.name.clone(),
                                kind: "symlink",
                                tree_digest: None,
                                executable: None,
                                size: None,
                                file_digest: None,
                                target: Some(target.clone()),
                            });
                        }
                    }
                }
                Ok(())
            }
            walk_ls(cat, tree_digest, "", 1, effective_max_depth, &mut entries)?;
            "directory"
        }
        ResolvedSubpathEntry::File {
            name,
            executable,
            size,
            file_digest,
        } => {
            entries.push(LsEntry {
                path: subpath_opt.clone().unwrap_or_else(|| name.clone()),
                name,
                kind: "file",
                tree_digest: None,
                executable: Some(executable),
                size: Some(size),
                file_digest: Some(file_digest.to_canonical()),
                target: None,
            });
            "file"
        }
        ResolvedSubpathEntry::Symlink { name, target } => {
            entries.push(LsEntry {
                path: subpath_opt.clone().unwrap_or_else(|| name.clone()),
                name,
                kind: "symlink",
                tree_digest: None,
                executable: None,
                size: None,
                file_digest: None,
                target: Some(target),
            });
            "symlink"
        }
    };

    Ok(InspectionOutcome::new(
        LsReport {
            store: store_summary,
            input: resolved.input,
            tree_digest: resolved.root_tree_digest.to_canonical(),
            snapshot_id: resolved
                .snapshot
                .as_ref()
                .map(|s| s.snapshot_id.to_string()),
            subpath: subpath_opt,
            target_kind,
            recursive: is_recursive,
            max_depth: opts.max_depth,
            entries,
        },
        warnings.drain_sorted(),
    ))
}

// ============================================================================
// `loom diff` Operand Grammar & Live Directory Walker (RFC 0007 §4)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffTarget {
    Stored(ParsedRef),
    LivePath(PathBuf),
}

impl DiffTarget {
    /// Purely syntactic operand parser (zero `Path::exists()` heuristics).
    ///
    /// 1. Explicit `path:<dir>` (verbatim remainder; empty fails with `InvalidRef`).
    /// 2. Unambiguous syntactic local paths (`.` / `..` / `./` / `../` / `/` / `\` /
    ///    Windows `[A-Za-z]:\` or `[A-Za-z]:/` / `/` or `\` appearing before any `:`).
    /// 3. Stored reference parsed via RFC 0001 `parse_ref`.
    pub fn parse(input: &str) -> Result<Self> {
        if let Some(rest) = input.strip_prefix("path:") {
            if rest.is_empty() {
                return Err(LoomError::InvalidRef {
                    input: input.to_owned(),
                    reason: "`path:` operand requires a non-empty local path".to_owned(),
                });
            }
            return Ok(DiffTarget::LivePath(PathBuf::from(rest)));
        }

        if is_syntactic_local_path(input) {
            return Ok(DiffTarget::LivePath(PathBuf::from(input)));
        }

        Ok(DiffTarget::Stored(parse_ref(input)?))
    }
}

fn is_syntactic_local_path(s: &str) -> bool {
    if s == "." || s == ".." {
        return true;
    }
    if s.starts_with("./")
        || s.starts_with("../")
        || s.starts_with('/')
        || s.starts_with(".\\")
        || s.starts_with("..\\")
        || s.starts_with('\\')
    {
        return true;
    }
    let bytes = s.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    let before_colon = s.split(':').next().unwrap_or(s);
    before_colon.contains('/') || before_colon.contains('\\')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NonCanonicalReason {
    NonUtf8Name,
    InvalidEntryName,
    SpecialFile,
    NonUtf8SymlinkTarget,
    InvalidSymlinkTarget,
    EscapingOrCyclicSymlink,
    DepthExceeded,
}

#[derive(Debug, Clone)]
pub struct NonCanonicalEntry {
    pub rel_path: String,
    pub reason: NonCanonicalReason,
    pub detail: String,
}

#[derive(Debug, Clone)]
enum LiveNode {
    Dir {
        entries: BTreeMap<String, LiveNode>,
        canonical_digest: Option<TreeDigest>,
    },
    File {
        abs_path: PathBuf,
        executable: bool,
        size: u64,
        file_digest: FileDigest,
    },
    Symlink {
        target: String,
    },
}

pub struct LiveTreeSnapshot {
    pub abs_root: PathBuf,
    root: LiveNode,
    pub non_canonical: Vec<NonCanonicalEntry>,
}

impl LiveTreeSnapshot {
    pub fn canonical_root_digest(&self) -> Option<TreeDigest> {
        if !self.non_canonical.is_empty() {
            return None;
        }
        match &self.root {
            LiveNode::Dir {
                canonical_digest, ..
            } => *canonical_digest,
            _ => None,
        }
    }
}

fn open_regular_file_nofollow(path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        OpenOptions::new().read(true).open(path)
    }
}

fn is_nofollow_race_err(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::NotFound {
        return true;
    }
    #[cfg(unix)]
    {
        if e.raw_os_error() == Some(libc::ELOOP) {
            return true;
        }
    }
    false
}

fn is_plain_regular_file(meta: &fs::Metadata) -> bool {
    if !meta.file_type().is_file() || meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return false;
        }
    }
    true
}

fn hash_live_file_with_quiescence(
    abs_root: &Path,
    abs_path: &Path,
) -> Result<(bool, u64, FileDigest)> {
    let mut file = open_regular_file_nofollow(abs_path).map_err(|e| {
        if is_nofollow_race_err(&e) {
            LoomError::DiffQuiescenceViolation {
                path: abs_root.to_path_buf(),
                detail: format!(
                    "file `{}` disappeared or became a symlink while reading",
                    abs_path.display()
                ),
            }
        } else {
            LoomError::Io(e)
        }
    })?;
    let pre_meta = file.metadata()?;
    if !is_plain_regular_file(&pre_meta) {
        return Err(LoomError::DiffQuiescenceViolation {
            path: abs_root.to_path_buf(),
            detail: format!("`{}` ceased to be a regular file while reading", abs_path.display()),
        });
    }
    let executable = unix_executable_flag(&pre_meta);
    let pre_id = file_identity_from_handle(&file, &pre_meta)?;

    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }

    let post_meta = file.metadata()?;
    let post_id = file_identity_from_handle(&file, &post_meta)?;
    if pre_id != post_id || total != pre_id.size {
        return Err(LoomError::DiffQuiescenceViolation {
            path: abs_root.to_path_buf(),
            detail: format!(
                "file `{}` was modified while reading (expected {} bytes, read {total})",
                abs_path.display(),
                pre_id.size
            ),
        });
    }

    let digest = if total == 0 {
        FileDigest::EMPTY
    } else {
        FileDigest(*hasher.finalize().as_bytes())
    };
    Ok((executable, total, digest))
}

fn chunk_live_file_with_quiescence(
    abs_root: &Path,
    abs_path: &Path,
    expected_size: u64,
    expected_digest: FileDigest,
) -> Result<ChunkMap> {
    let file = open_regular_file_nofollow(abs_path).map_err(|e| {
        if is_nofollow_race_err(&e) {
            LoomError::DiffQuiescenceViolation {
                path: abs_root.to_path_buf(),
                detail: format!(
                    "file `{}` disappeared or became a symlink while chunking",
                    abs_path.display()
                ),
            }
        } else {
            LoomError::Io(e)
        }
    })?;
    let pre_meta = file.metadata()?;
    if !is_plain_regular_file(&pre_meta) {
        return Err(LoomError::DiffQuiescenceViolation {
            path: abs_root.to_path_buf(),
            detail: format!(
                "`{}` ceased to be a regular file while chunking",
                abs_path.display()
            ),
        });
    }
    let pre_id = file_identity_from_handle(&file, &pre_meta)?;
    if pre_id.size != expected_size {
        return Err(LoomError::DiffQuiescenceViolation {
            path: abs_root.to_path_buf(),
            detail: format!(
                "file `{}` size changed between hash and chunk pass (expected {expected_size}, saw {})",
                abs_path.display(),
                pre_id.size
            ),
        });
    }
    let cm = chunk_file_readonly(&file, pre_id.size, ChunkProfileParams::BASELINE).map_err(|e| {
        if matches!(e, LoomError::Wire(ref msg) if msg.contains("changed during read") || msg.contains("grew during read")) {
            LoomError::DiffQuiescenceViolation {
                path: abs_root.to_path_buf(),
                detail: format!("file `{}` changed while chunking: {e}", abs_path.display()),
            }
        } else {
            e
        }
    })?;
    let post_meta = file.metadata()?;
    let post_id = file_identity_from_handle(&file, &post_meta)?;
    if pre_id != post_id {
        return Err(LoomError::DiffQuiescenceViolation {
            path: abs_root.to_path_buf(),
            detail: format!("file `{}` was modified while chunking", abs_path.display()),
        });
    }
    let Some(cm) = cm else {
        return Err(LoomError::DiffQuiescenceViolation {
            path: abs_root.to_path_buf(),
            detail: format!(
                "non-empty file `{}` became empty between hash and chunk pass",
                abs_path.display()
            ),
        });
    };
    if cm.file_digest != expected_digest || cm.size != expected_size {
        return Err(LoomError::DiffQuiescenceViolation {
            path: abs_root.to_path_buf(),
            detail: format!(
                "file `{}` content changed between hash and chunk pass",
                abs_path.display()
            ),
        });
    }
    Ok(cm)
}

#[derive(Debug)]
enum PendingNode {
    Dir {
        entries: BTreeMap<String, PendingNode>,
        has_non_canonical_descendant: bool,
    },
    File {
        abs_path: PathBuf,
        file_idx: usize,
    },
    Symlink {
        target: String,
    },
}

fn strip_trailing_separators(path: &Path) -> PathBuf {
    let raw = path.as_os_str().to_string_lossy();
    let trimmed = raw.trim_end_matches(|c| {
        if cfg!(windows) {
            c == '/' || c == '\\'
        } else {
            c == '/'
        }
    });
    if trimmed.is_empty() {
        return path.to_path_buf();
    }
    // Preserve Windows drive roots like `C:\`
    #[cfg(windows)]
    {
        let bytes = trimmed.as_bytes();
        if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return PathBuf::from(format!("{trimmed}\\"));
        }
    }
    PathBuf::from(trimmed)
}

fn normalize_live_symlink_target(raw_target: &str) -> String {
    #[cfg(windows)]
    {
        let bytes = raw_target.as_bytes();
        let is_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
        if !raw_target.starts_with('\\') && !raw_target.starts_with('/') && !is_drive {
            return raw_target.replace('\\', "/");
        }
    }
    raw_target.to_owned()
}

/// Strictly read-only live directory walker for `loom diff` (RFC 0007 §4).
///
/// - Never creates or touches `~/.loom/store` or mutates `root`.
/// - Streams regular files through BLAKE3 in parallel via `rayon` with `O_NOFOLLOW`
///   and per-file pre/post `FileIdentity` quiescence verification.
/// - Records non-canonical entries (escaping/cyclic symlinks, special files, non-UTF-8
///   names, excessive depth) as structured `NonCanonicalEntry` items rather than
///   aborting on the first hit so callers still receive the full diff.
pub fn build_live_tree_readonly(root: &Path) -> Result<LiveTreeSnapshot> {
    let cwd = std::env::current_dir()?;
    build_live_tree_readonly_from(root, &cwd)
}

pub fn build_live_tree_readonly_from(root: &Path, start_dir: &Path) -> Result<LiveTreeSnapshot> {
    let joined = if root.is_absolute() {
        root.to_path_buf()
    } else {
        start_dir.join(root)
    };
    let abs_root = strip_trailing_separators(&joined);
    let meta = match fs::symlink_metadata(&abs_root) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(LoomError::NotFound(root.display().to_string()));
        }
        Err(e) => return Err(LoomError::Io(e)),
    };
    if !meta.file_type().is_dir() || meta.file_type().is_symlink() {
        return Err(LoomError::Projection {
            path: root.display().to_string(),
            reason: "live diff path must be a real directory, not a file or symlink".to_owned(),
        });
    }
    let canon_root = fs::canonicalize(&abs_root).unwrap_or(abs_root);

    let mut files_to_hash: Vec<PathBuf> = Vec::new();
    let mut non_canonical: Vec<NonCanonicalEntry> = Vec::new();

    fn walk_dir(
        dir: &Path,
        abs_root: &Path,
        rel_prefix: &str,
        depth: usize,
        files_to_hash: &mut Vec<PathBuf>,
        non_canonical: &mut Vec<NonCanonicalEntry>,
    ) -> Result<PendingNode> {
        let mut entries: BTreeMap<String, PendingNode> = BTreeMap::new();
        let mut has_non_canonical = false;

        let read_dir = fs::read_dir(dir).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                LoomError::DiffQuiescenceViolation {
                    path: abs_root.to_path_buf(),
                    detail: format!("directory `{}` disappeared while walking", dir.display()),
                }
            } else {
                LoomError::Io(e)
            }
        })?;

        for item_res in read_dir {
            let item = item_res?;
            let os_name = item.file_name();
            let path = item.path();
            let Some(name) = os_name.to_str() else {
                let lossy = os_name.to_string_lossy();
                let rel_path = if rel_prefix.is_empty() {
                    lossy.into_owned()
                } else {
                    format!("{rel_prefix}/{lossy}")
                };
                non_canonical.push(NonCanonicalEntry {
                    rel_path,
                    reason: NonCanonicalReason::NonUtf8Name,
                    detail: "entry filename is not valid UTF-8".to_owned(),
                });
                has_non_canonical = true;
                continue;
            };
            let rel_path = if rel_prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{rel_prefix}/{name}")
            };
            if let Err(e) = validate_tier_a_name(name) {
                non_canonical.push(NonCanonicalEntry {
                    rel_path,
                    reason: NonCanonicalReason::InvalidEntryName,
                    detail: e.to_string(),
                });
                has_non_canonical = true;
                continue;
            }

            let meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(LoomError::DiffQuiescenceViolation {
                        path: abs_root.to_path_buf(),
                        detail: format!("entry `{rel_path}` disappeared while walking"),
                    });
                }
                Err(e) => return Err(LoomError::Io(e)),
            };
            let ft = meta.file_type();
            if ft.is_dir() {
                if depth + 1 > MAX_TREE_DEPTH {
                    non_canonical.push(NonCanonicalEntry {
                        rel_path,
                        reason: NonCanonicalReason::DepthExceeded,
                        detail: format!("directory nesting depth exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"),
                    });
                    has_non_canonical = true;
                    continue;
                }
                let child = walk_dir(
                    &path,
                    abs_root,
                    &rel_path,
                    depth + 1,
                    files_to_hash,
                    non_canonical,
                )?;
                if let PendingNode::Dir {
                    has_non_canonical_descendant: true,
                    ..
                } = &child
                {
                    has_non_canonical = true;
                }
                entries.insert(name.to_owned(), child);
            } else if ft.is_file() {
                let file_idx = files_to_hash.len();
                files_to_hash.push(path);
                entries.insert(
                    name.to_owned(),
                    PendingNode::File {
                        abs_path: files_to_hash[file_idx].clone(),
                        file_idx,
                    },
                );
            } else if ft.is_symlink() {
                let raw_target = fs::read_link(&path).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        LoomError::DiffQuiescenceViolation {
                            path: abs_root.to_path_buf(),
                            detail: format!("symlink `{rel_path}` disappeared while reading"),
                        }
                    } else {
                        LoomError::Io(e)
                    }
                })?;
                let Some(target_str) = raw_target.to_str() else {
                    non_canonical.push(NonCanonicalEntry {
                        rel_path,
                        reason: NonCanonicalReason::NonUtf8SymlinkTarget,
                        detail: "symlink target is not valid UTF-8".to_owned(),
                    });
                    has_non_canonical = true;
                    continue;
                };
                let normalized_target = normalize_live_symlink_target(target_str);
                if let Err(e) = validate_wire_symlink_target(&normalized_target) {
                    non_canonical.push(NonCanonicalEntry {
                        rel_path,
                        reason: NonCanonicalReason::InvalidSymlinkTarget,
                        detail: e.to_string(),
                    });
                    has_non_canonical = true;
                    continue;
                }
                entries.insert(
                    name.to_owned(),
                    PendingNode::Symlink {
                        target: normalized_target,
                    },
                );
            } else {
                non_canonical.push(NonCanonicalEntry {
                    rel_path,
                    reason: NonCanonicalReason::SpecialFile,
                    detail: "unsupported special file (FIFO, socket, or device node)".to_owned(),
                });
                has_non_canonical = true;
            }
        }

        Ok(PendingNode::Dir {
            entries,
            has_non_canonical_descendant: has_non_canonical,
        })
    }

    let pending_root = walk_dir(
        &canon_root,
        &canon_root,
        "",
        0,
        &mut files_to_hash,
        &mut non_canonical,
    )?;

    // Parallel streaming BLAKE3 + per-file handle executable-bit & quiescence verification.
    let hashed: Vec<(bool, u64, FileDigest)> = files_to_hash
        .par_iter()
        .map(|p| hash_live_file_with_quiescence(&canon_root, p))
        .collect::<Result<Vec<_>>>()?;

    // Materialize into LiveNode tree (initial pass before symlink containment check).
    fn materialize_pending(node: PendingNode, hashed: &[(bool, u64, FileDigest)]) -> LiveNode {
        match node {
            PendingNode::Dir { entries, .. } => LiveNode::Dir {
                entries: entries
                    .into_iter()
                    .map(|(k, v)| (k, materialize_pending(v, hashed)))
                    .collect(),
                canonical_digest: None,
            },
            PendingNode::File { abs_path, file_idx } => {
                let (executable, size, file_digest) = hashed[file_idx];
                LiveNode::File {
                    abs_path,
                    executable,
                    size,
                    file_digest,
                }
            }
            PendingNode::Symlink { target } => LiveNode::Symlink { target },
        }
    }

    let mut root_node = materialize_pending(pending_root, &hashed);

    // Check every symlink in the live tree for root escape or cycle against the live structure.
    let mut bad_symlinks: Vec<(Vec<String>, String)> = Vec::new();
    {
        fn collect_symlinks(
            node: &LiveNode,
            path: &mut Vec<String>,
            out: &mut Vec<(Vec<String>, String)>,
        ) {
            if let LiveNode::Dir { entries, .. } = node {
                for (name, child) in entries {
                    path.push(name.clone());
                    match child {
                        LiveNode::Dir { .. } => collect_symlinks(child, path, out),
                        LiveNode::Symlink { target } => out.push((path.clone(), target.clone())),
                        LiveNode::File { .. } => {}
                    }
                    path.pop();
                }
            }
        }
        let mut symlinks = Vec::new();
        collect_symlinks(&root_node, &mut Vec::new(), &mut symlinks);
        for (link_path, target) in symlinks {
            if let Err(reason) = validate_live_symlink(&root_node, &link_path, &target) {
                bad_symlinks.push((link_path, reason));
            }
        }
    }

    // Remove escaping/cyclic symlinks from canonical LiveNode entries and record them in non_canonical.
    for (link_path, reason) in bad_symlinks {
        remove_live_entry(&mut root_node, &link_path);
        non_canonical.push(NonCanonicalEntry {
            rel_path: link_path.join("/"),
            reason: NonCanonicalReason::EscapingOrCyclicSymlink,
            detail: reason,
        });
    }

    // Mark which directories have any non-canonical descendant so canonical_digest is only
    // populated on completely canonical subtrees.
    let mut dirty_dirs: HashSet<String> = HashSet::new();
    for nc in &non_canonical {
        dirty_dirs.insert(String::new()); // root
        let mut acc = String::new();
        let segs: Vec<&str> = nc.rel_path.split('/').collect();
        for seg in &segs[..segs.len().saturating_sub(1)] {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(seg);
            dirty_dirs.insert(acc.clone());
        }
    }

    fn compute_digests(node: &mut LiveNode, rel_dir: &str, dirty_dirs: &HashSet<String>) -> Result<Option<TreeDigest>> {
        match node {
            LiveNode::Dir {
                entries,
                canonical_digest,
            } => {
                let mut tree_entries = Vec::with_capacity(entries.len());
                let mut all_canonical = !dirty_dirs.contains(rel_dir);
                for (name, child) in entries.iter_mut() {
                    let child_rel = if rel_dir.is_empty() {
                        name.clone()
                    } else {
                        format!("{rel_dir}/{name}")
                    };
                    match child {
                        LiveNode::Dir { .. } => {
                            let child_dig = compute_digests(child, &child_rel, dirty_dirs)?;
                            if let Some(d) = child_dig {
                                tree_entries.push(TreeEntry {
                                    name: name.clone(),
                                    kind: TreeEntryKind::Directory { tree_digest: d },
                                });
                            } else {
                                all_canonical = false;
                            }
                        }
                        LiveNode::File {
                            executable,
                            size,
                            file_digest,
                            ..
                        } => {
                            tree_entries.push(TreeEntry {
                                name: name.clone(),
                                kind: TreeEntryKind::File {
                                    executable: *executable,
                                    size: *size,
                                    file_digest: *file_digest,
                                },
                            });
                        }
                        LiveNode::Symlink { target } => {
                            tree_entries.push(TreeEntry {
                                name: name.clone(),
                                kind: TreeEntryKind::Symlink {
                                    target: target.clone(),
                                },
                            });
                        }
                    }
                }
                if all_canonical {
                    let tree = Tree::new_canonical(tree_entries)?;
                    let dig = tree.digest()?;
                    *canonical_digest = Some(dig);
                    Ok(Some(dig))
                } else {
                    *canonical_digest = None;
                    Ok(None)
                }
            }
            _ => Ok(None),
        }
    }

    compute_digests(&mut root_node, "", &dirty_dirs)?;
    non_canonical.sort_by(|a, b| a.rel_path.as_bytes().cmp(b.rel_path.as_bytes()));

    Ok(LiveTreeSnapshot {
        abs_root: canon_root,
        root: root_node,
        non_canonical,
    })
}

fn remove_live_entry(root: &mut LiveNode, path: &[String]) {
    if path.is_empty() {
        return;
    }
    let mut cur = root;
    for seg in &path[..path.len() - 1] {
        match cur {
            LiveNode::Dir { entries, .. } => {
                let Some(next) = entries.get_mut(seg) else {
                    return;
                };
                cur = next;
            }
            _ => return,
        }
    }
    if let LiveNode::Dir { entries, .. } = cur {
        entries.remove(&path[path.len() - 1]);
    }
}

fn lookup_live_node<'a>(root: &'a LiveNode, path: &[String]) -> Option<&'a LiveNode> {
    let mut cur = root;
    for seg in path {
        match cur {
            LiveNode::Dir { entries, .. } => cur = entries.get(seg)?,
            _ => return None,
        }
    }
    Some(cur)
}

/// Validate a symlink inside a live `LiveNode` tree for root escapes and cycles (matching RFC 0001 §6).
fn validate_live_symlink(
    root: &LiveNode,
    link_path: &[String],
    initial_target: &str,
) -> std::result::Result<(), String> {
    let parent_dir = &link_path[..link_path.len() - 1];
    let mut current_dir: Vec<String> = parent_dir.to_vec();
    enum StackItem {
        Segment(String),
        ExitSymlink(Vec<String>),
    }
    let mut remaining: Vec<StackItem> = initial_target
        .split('/')
        .rev()
        .map(|s| StackItem::Segment(s.to_owned()))
        .collect();
    let mut hops: usize = 0;
    let mut active_chain: HashSet<Vec<String>> = HashSet::new();
    active_chain.insert(link_path.to_vec());

    while let Some(item) = remaining.pop() {
        let seg = match item {
            StackItem::ExitSymlink(done) => {
                active_chain.remove(&done);
                continue;
            }
            StackItem::Segment(s) => s,
        };
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if current_dir.pop().is_none() {
                return Err(format!("symlink target `{initial_target}` escapes directory root"));
            }
            continue;
        }
        let mut next_path = current_dir.clone();
        next_path.push(seg.clone());
        match lookup_live_node(root, &next_path) {
            Some(LiveNode::Dir { .. }) => {
                current_dir.push(seg);
            }
            Some(LiveNode::File { .. }) => {
                // Remaining non-ExitSymlink segments after a file cannot traverse further,
                // which is dangling-inside-root unless a later `..` escapes; check remaining segments.
                current_dir.push(seg);
            }
            Some(LiveNode::Symlink { target }) => {
                if !active_chain.insert(next_path.clone()) {
                    return Err(format!("symlink cycle detected through `{}`", next_path.join("/")));
                }
                hops += 1;
                if hops > 40 {
                    return Err("symlink resolution exceeded 40-hop limit".to_owned());
                }
                remaining.push(StackItem::ExitSymlink(next_path));
                for tseg in target.split('/').rev() {
                    remaining.push(StackItem::Segment(tseg.to_owned()));
                }
            }
            None => {
                // Dangling path segment; keep walking remaining `..` so `missing/../../..` still
                // fails if it escapes root.
                current_dir.push(seg);
            }
        }
    }
    Ok(())
}

// ============================================================================
// `loom diff` (RFC 0007 §4)
// ============================================================================

#[derive(Debug, Clone, Default)]
pub struct DiffOptions {
    pub chunks: bool,
    pub stat: bool,
    pub manifest_path: Option<PathBuf>,
    pub start_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffEndpointKind {
    Stored,
    LiveDirectory,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiffEndpoint {
    pub kind: DiffEndpointKind,
    pub input: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subpath: Option<String>,
    pub tree_digest: Observation<String>,
    pub snapshot_id: Option<String>,
    pub executable_bits: Observation<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_metadata: Option<Observation<bool>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffChangeKind {
    Added,
    Removed,
    ModifiedContent,
    ModifiedExecutable,
    ModifiedSymlink,
    TypeChanged,
    ExecutableUnobservable,
    NonCanonical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChunkReuseStatus {
    ReusedSameFile,
    ReusedOtherFile,
    New,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileChunkEntryDelta {
    pub offset: u64,
    pub length: u32,
    pub chunk_digest: String,
    pub reuse: ChunkReuseStatus,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileChunkDelta {
    pub profile_id: u32,
    pub new_chunk_bytes: u64,
    pub reused_chunk_bytes: u64,
    pub new_chunks: usize,
    pub reused_chunks: usize,
    pub chunks: Vec<FileChunkEntryDelta>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiffChange {
    pub path: String,
    pub kind: DiffChangeKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left_kind: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub right_kind: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub right_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left_executable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub right_executable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executable_changed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub right_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left_target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub right_target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub side: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub non_canonical_reason: Option<NonCanonicalReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk_delta: Option<FileChunkDelta>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChunkDiffSummary {
    pub new_chunk_bytes: u64,
    pub reused_chunk_bytes: u64,
    pub removed_chunk_bytes: u64,
    pub new_chunks: usize,
    pub reused_chunks: usize,
    pub removed_chunks: usize,
    pub left_profile_ids: Vec<u32>,
    pub right_profile_ids: Vec<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiffSummary {
    pub added: usize,
    pub removed: usize,
    pub modified_content: usize,
    pub modified_executable: usize,
    pub modified_symlink: usize,
    pub type_changed: usize,
    pub executable_unobservable: usize,
    pub non_canonical: usize,
    pub added_logical_bytes: u64,
    pub removed_logical_bytes: u64,
    pub modified_left_logical_bytes: u64,
    pub modified_right_logical_bytes: u64,
    pub net_logical_bytes_delta: i128,
    pub chunks: Observation<ChunkDiffSummary>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiffReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<StoreSummary>,
    pub left: DiffEndpoint,
    pub right: DiffEndpoint,
    pub identical: bool,
    pub content_identical: bool,
    pub folded_subtrees: u64,
    pub summary: DiffSummary,
    pub changes: Vec<DiffChange>,
}

fn live_exec_observation() -> Observation<bool> {
    #[cfg(unix)]
    {
        Observation::observed(true, ObservationSource::DiskWalk)
    }
    #[cfg(not(unix))]
    {
        Observation::not_tested("host filesystem does not store POSIX executable mode bits")
    }
}

fn exec_bits_observable(left: &Observation<bool>, right: &Observation<bool>) -> bool {
    left.status == ObservationStatus::Observed && right.status == ObservationStatus::Observed
}

/// Abstract entry view unifying stored catalog trees and live in-memory trees for symmetric diffing.
enum UnifiedSide<'a> {
    Stored { cat: &'a Catalog },
    Live,
}

enum UnifiedNode<'a> {
    StoredDir(TreeDigest),
    StoredFile {
        executable: bool,
        size: u64,
        file_digest: FileDigest,
    },
    StoredSymlink(String),
    Live(&'a LiveNode),
}

impl<'a> UnifiedNode<'a> {
    fn kind_label(&self) -> &'static str {
        match self {
            UnifiedNode::StoredDir(_) | UnifiedNode::Live(LiveNode::Dir { .. }) => "dir",
            UnifiedNode::StoredFile { .. } | UnifiedNode::Live(LiveNode::File { .. }) => "file",
            UnifiedNode::StoredSymlink(_) | UnifiedNode::Live(LiveNode::Symlink { .. }) => "symlink",
        }
    }

    fn canonical_dir_digest(&self) -> Option<TreeDigest> {
        match self {
            UnifiedNode::StoredDir(td) => Some(*td),
            UnifiedNode::Live(LiveNode::Dir {
                canonical_digest, ..
            }) => *canonical_digest,
            _ => None,
        }
    }
}

struct ChunkTrackingItem {
    change_idx: usize,
    left_file_digest: Option<FileDigest>,
    right_file_digest: Option<FileDigest>,
}

struct DiffCollector {
    changes: Vec<DiffChange>,
    chunk_items: Vec<ChunkTrackingItem>,
    folded_subtrees: u64,
    exec_observable: bool,
    added_bytes: u64,
    removed_bytes: u64,
    mod_left_bytes: u64,
    mod_right_bytes: u64,
}

impl DiffCollector {
    fn new(exec_observable: bool) -> Self {
        Self {
            changes: Vec::new(),
            chunk_items: Vec::new(),
            folded_subtrees: 0,
            exec_observable,
            added_bytes: 0,
            removed_bytes: 0,
            mod_left_bytes: 0,
            mod_right_bytes: 0,
        }
    }

    fn collect_added_node(
        &mut self,
        side: &UnifiedSide<'_>,
        node: UnifiedNode<'_>,
        rel_path: &str,
    ) -> Result<()> {
        match node {
            UnifiedNode::StoredDir(td) => {
                let UnifiedSide::Stored { cat } = side else {
                    unreachable!();
                };
                let tree = cat.get_tree(td)?.ok_or_else(|| {
                    LoomError::CatalogIntegrity(format!("missing Tree object {}", td.to_canonical()))
                })?;
                if tree.entries.is_empty() && !rel_path.is_empty() {
                    self.changes.push(DiffChange {
                        path: rel_path.to_owned(),
                        kind: DiffChangeKind::Added,
                        left_kind: None,
                        right_kind: Some("dir"),
                        left_size: None,
                        right_size: None,
                        left_executable: None,
                        right_executable: None,
                        executable_changed: None,
                        left_digest: None,
                        right_digest: Some(td.to_canonical()),
                        left_target: None,
                        right_target: None,
                        side: None,
                        non_canonical_reason: None,
                        detail: None,
                        chunk_delta: None,
                    });
                    return Ok(());
                }
                for entry in tree.entries {
                    let child_path = if rel_path.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{rel_path}/{}", entry.name)
                    };
                    let child = match entry.kind {
                        TreeEntryKind::Directory { tree_digest } => UnifiedNode::StoredDir(tree_digest),
                        TreeEntryKind::File {
                            executable,
                            size,
                            file_digest,
                        } => UnifiedNode::StoredFile {
                            executable,
                            size,
                            file_digest,
                        },
                        TreeEntryKind::Symlink { target } => UnifiedNode::StoredSymlink(target),
                    };
                    self.collect_added_node(side, child, &child_path)?;
                }
            }
            UnifiedNode::Live(LiveNode::Dir {
                entries,
                canonical_digest,
            }) => {
                if entries.is_empty() && !rel_path.is_empty() {
                    self.changes.push(DiffChange {
                        path: rel_path.to_owned(),
                        kind: DiffChangeKind::Added,
                        left_kind: None,
                        right_kind: Some("dir"),
                        left_size: None,
                        right_size: None,
                        left_executable: None,
                        right_executable: None,
                        executable_changed: None,
                        left_digest: None,
                        right_digest: canonical_digest.map(|d| d.to_canonical()),
                        left_target: None,
                        right_target: None,
                        side: None,
                        non_canonical_reason: None,
                        detail: None,
                        chunk_delta: None,
                    });
                    return Ok(());
                }
                for (name, child) in entries {
                    let child_path = if rel_path.is_empty() {
                        name.clone()
                    } else {
                        format!("{rel_path}/{name}")
                    };
                    self.collect_added_node(side, UnifiedNode::Live(child), &child_path)?;
                }
            }
            UnifiedNode::StoredFile {
                executable,
                size,
                file_digest,
            } => {
                self.added_bytes = self.added_bytes.saturating_add(size);
                let idx = self.changes.len();
                self.changes.push(DiffChange {
                    path: rel_path.to_owned(),
                    kind: DiffChangeKind::Added,
                    left_kind: None,
                    right_kind: Some("file"),
                    left_size: None,
                    right_size: Some(size),
                    left_executable: None,
                    right_executable: Some(executable),
                    executable_changed: None,
                    left_digest: None,
                    right_digest: Some(file_digest.to_canonical()),
                    left_target: None,
                    right_target: None,
                    side: None,
                    non_canonical_reason: None,
                    detail: None,
                    chunk_delta: None,
                });
                if size > 0 {
                    self.chunk_items.push(ChunkTrackingItem {
                        change_idx: idx,
                        left_file_digest: None,
                        right_file_digest: Some(file_digest),
                    });
                }
            }
            UnifiedNode::Live(LiveNode::File {
                executable,
                size,
                file_digest,
                ..
            }) => {
                self.added_bytes = self.added_bytes.saturating_add(*size);
                let idx = self.changes.len();
                self.changes.push(DiffChange {
                    path: rel_path.to_owned(),
                    kind: DiffChangeKind::Added,
                    left_kind: None,
                    right_kind: Some("file"),
                    left_size: None,
                    right_size: Some(*size),
                    left_executable: None,
                    right_executable: Some(*executable),
                    executable_changed: None,
                    left_digest: None,
                    right_digest: Some(file_digest.to_canonical()),
                    left_target: None,
                    right_target: None,
                    side: None,
                    non_canonical_reason: None,
                    detail: None,
                    chunk_delta: None,
                });
                if *size > 0 {
                    self.chunk_items.push(ChunkTrackingItem {
                        change_idx: idx,
                        left_file_digest: None,
                        right_file_digest: Some(*file_digest),
                    });
                }
            }
            UnifiedNode::StoredSymlink(target) => {
                self.changes.push(DiffChange {
                    path: rel_path.to_owned(),
                    kind: DiffChangeKind::Added,
                    left_kind: None,
                    right_kind: Some("symlink"),
                    left_size: None,
                    right_size: None,
                    left_executable: None,
                    right_executable: None,
                    executable_changed: None,
                    left_digest: None,
                    right_digest: None,
                    left_target: None,
                    right_target: Some(target),
                    side: None,
                    non_canonical_reason: None,
                    detail: None,
                    chunk_delta: None,
                });
            }
            UnifiedNode::Live(LiveNode::Symlink { target }) => {
                self.changes.push(DiffChange {
                    path: rel_path.to_owned(),
                    kind: DiffChangeKind::Added,
                    left_kind: None,
                    right_kind: Some("symlink"),
                    left_size: None,
                    right_size: None,
                    left_executable: None,
                    right_executable: None,
                    executable_changed: None,
                    left_digest: None,
                    right_digest: None,
                    left_target: None,
                    right_target: Some(target.clone()),
                    side: None,
                    non_canonical_reason: None,
                    detail: None,
                    chunk_delta: None,
                });
            }
        }
        Ok(())
    }

    fn collect_removed_node(
        &mut self,
        side: &UnifiedSide<'_>,
        node: UnifiedNode<'_>,
        rel_path: &str,
    ) -> Result<()> {
        match node {
            UnifiedNode::StoredDir(td) => {
                let UnifiedSide::Stored { cat } = side else {
                    unreachable!();
                };
                let tree = cat.get_tree(td)?.ok_or_else(|| {
                    LoomError::CatalogIntegrity(format!("missing Tree object {}", td.to_canonical()))
                })?;
                if tree.entries.is_empty() && !rel_path.is_empty() {
                    self.changes.push(DiffChange {
                        path: rel_path.to_owned(),
                        kind: DiffChangeKind::Removed,
                        left_kind: Some("dir"),
                        right_kind: None,
                        left_size: None,
                        right_size: None,
                        left_executable: None,
                        right_executable: None,
                        executable_changed: None,
                        left_digest: Some(td.to_canonical()),
                        right_digest: None,
                        left_target: None,
                        right_target: None,
                        side: None,
                        non_canonical_reason: None,
                        detail: None,
                        chunk_delta: None,
                    });
                    return Ok(());
                }
                for entry in tree.entries {
                    let child_path = if rel_path.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{rel_path}/{}", entry.name)
                    };
                    let child = match entry.kind {
                        TreeEntryKind::Directory { tree_digest } => UnifiedNode::StoredDir(tree_digest),
                        TreeEntryKind::File {
                            executable,
                            size,
                            file_digest,
                        } => UnifiedNode::StoredFile {
                            executable,
                            size,
                            file_digest,
                        },
                        TreeEntryKind::Symlink { target } => UnifiedNode::StoredSymlink(target),
                    };
                    self.collect_removed_node(side, child, &child_path)?;
                }
            }
            UnifiedNode::Live(LiveNode::Dir {
                entries,
                canonical_digest,
            }) => {
                if entries.is_empty() && !rel_path.is_empty() {
                    self.changes.push(DiffChange {
                        path: rel_path.to_owned(),
                        kind: DiffChangeKind::Removed,
                        left_kind: Some("dir"),
                        right_kind: None,
                        left_size: None,
                        right_size: None,
                        left_executable: None,
                        right_executable: None,
                        executable_changed: None,
                        left_digest: canonical_digest.map(|d| d.to_canonical()),
                        right_digest: None,
                        left_target: None,
                        right_target: None,
                        side: None,
                        non_canonical_reason: None,
                        detail: None,
                        chunk_delta: None,
                    });
                    return Ok(());
                }
                for (name, child) in entries {
                    let child_path = if rel_path.is_empty() {
                        name.clone()
                    } else {
                        format!("{rel_path}/{name}")
                    };
                    self.collect_removed_node(side, UnifiedNode::Live(child), &child_path)?;
                }
            }
            UnifiedNode::StoredFile {
                executable,
                size,
                file_digest,
            } => {
                self.removed_bytes = self.removed_bytes.saturating_add(size);
                self.changes.push(DiffChange {
                    path: rel_path.to_owned(),
                    kind: DiffChangeKind::Removed,
                    left_kind: Some("file"),
                    right_kind: None,
                    left_size: Some(size),
                    right_size: None,
                    left_executable: Some(executable),
                    right_executable: None,
                    executable_changed: None,
                    left_digest: Some(file_digest.to_canonical()),
                    right_digest: None,
                    left_target: None,
                    right_target: None,
                    side: None,
                    non_canonical_reason: None,
                    detail: None,
                    chunk_delta: None,
                });
            }
            UnifiedNode::Live(LiveNode::File {
                executable,
                size,
                file_digest,
                ..
            }) => {
                self.removed_bytes = self.removed_bytes.saturating_add(*size);
                self.changes.push(DiffChange {
                    path: rel_path.to_owned(),
                    kind: DiffChangeKind::Removed,
                    left_kind: Some("file"),
                    right_kind: None,
                    left_size: Some(*size),
                    right_size: None,
                    left_executable: Some(*executable),
                    right_executable: None,
                    executable_changed: None,
                    left_digest: Some(file_digest.to_canonical()),
                    right_digest: None,
                    left_target: None,
                    right_target: None,
                    side: None,
                    non_canonical_reason: None,
                    detail: None,
                    chunk_delta: None,
                });
            }
            UnifiedNode::StoredSymlink(target) => {
                self.changes.push(DiffChange {
                    path: rel_path.to_owned(),
                    kind: DiffChangeKind::Removed,
                    left_kind: Some("symlink"),
                    right_kind: None,
                    left_size: None,
                    right_size: None,
                    left_executable: None,
                    right_executable: None,
                    executable_changed: None,
                    left_digest: None,
                    right_digest: None,
                    left_target: Some(target),
                    right_target: None,
                    side: None,
                    non_canonical_reason: None,
                    detail: None,
                    chunk_delta: None,
                });
            }
            UnifiedNode::Live(LiveNode::Symlink { target }) => {
                self.changes.push(DiffChange {
                    path: rel_path.to_owned(),
                    kind: DiffChangeKind::Removed,
                    left_kind: Some("symlink"),
                    right_kind: None,
                    left_size: None,
                    right_size: None,
                    left_executable: None,
                    right_executable: None,
                    executable_changed: None,
                    left_digest: None,
                    right_digest: None,
                    left_target: Some(target.clone()),
                    right_target: None,
                    side: None,
                    non_canonical_reason: None,
                    detail: None,
                    chunk_delta: None,
                });
            }
        }
        Ok(())
    }

    fn sum_logical_bytes(&self, side: &UnifiedSide<'_>, node: &UnifiedNode<'_>) -> Result<u64> {
        match node {
            UnifiedNode::StoredDir(td) => {
                let UnifiedSide::Stored { cat, .. } = side else {
                    unreachable!();
                };
                let tree = cat.get_tree(*td)?.ok_or_else(|| {
                    LoomError::CatalogIntegrity(format!("missing Tree object {}", td.to_canonical()))
                })?;
                let mut total: u64 = 0;
                for e in &tree.entries {
                    let child = match &e.kind {
                        TreeEntryKind::Directory { tree_digest } => {
                            UnifiedNode::StoredDir(*tree_digest)
                        }
                        TreeEntryKind::File {
                            executable,
                            size,
                            file_digest,
                        } => UnifiedNode::StoredFile {
                            executable: *executable,
                            size: *size,
                            file_digest: *file_digest,
                        },
                        TreeEntryKind::Symlink { target } => {
                            UnifiedNode::StoredSymlink(target.clone())
                        }
                    };
                    total = total.saturating_add(self.sum_logical_bytes(side, &child)?);
                }
                Ok(total)
            }
            UnifiedNode::Live(LiveNode::Dir { entries, .. }) => {
                let mut total: u64 = 0;
                for child in entries.values() {
                    total = total.saturating_add(
                        self.sum_logical_bytes(side, &UnifiedNode::Live(child))?,
                    );
                }
                Ok(total)
            }
            UnifiedNode::StoredFile { size, .. } | UnifiedNode::Live(LiveNode::File { size, .. }) => {
                Ok(*size)
            }
            UnifiedNode::StoredSymlink(_) | UnifiedNode::Live(LiveNode::Symlink { .. }) => Ok(0),
        }
    }

    fn diff_nodes(
        &mut self,
        left_side: &UnifiedSide<'_>,
        right_side: &UnifiedSide<'_>,
        left: UnifiedNode<'_>,
        right: UnifiedNode<'_>,
        rel_path: &str,
    ) -> Result<()> {
        if left.kind_label() != right.kind_label() {
            let lbytes = self.sum_logical_bytes(left_side, &left)?;
            let rbytes = self.sum_logical_bytes(right_side, &right)?;
            self.removed_bytes = self.removed_bytes.saturating_add(lbytes);
            self.added_bytes = self.added_bytes.saturating_add(rbytes);
            self.changes.push(DiffChange {
                path: if rel_path.is_empty() {
                    ".".to_owned()
                } else {
                    rel_path.to_owned()
                },
                kind: DiffChangeKind::TypeChanged,
                left_kind: Some(left.kind_label()),
                right_kind: Some(right.kind_label()),
                left_size: Some(lbytes),
                right_size: Some(rbytes),
                left_executable: None,
                right_executable: None,
                executable_changed: None,
                left_digest: None,
                right_digest: None,
                left_target: None,
                right_target: None,
                side: None,
                non_canonical_reason: None,
                detail: None,
                chunk_delta: None,
            });
            return Ok(());
        }

        // Both directories
        if left.kind_label() == "dir" {
            // O(1) Merkle subtree folding when both sides have matching canonical TreeDigests!
            if let (Some(ld), Some(rd)) = (left.canonical_dir_digest(), right.canonical_dir_digest())
                && ld == rd
            {
                self.folded_subtrees += 1;
                return Ok(());
            }

            let left_entries = list_dir_children(left_side, left)?;
            let right_entries = list_dir_children(right_side, right)?;

            // Two-pointer linear merge on strictly UTF-8-sorted entries.
            let mut li = 0;
            let mut ri = 0;
            let mut left_vec: Vec<(String, UnifiedNode<'_>)> = left_entries;
            let mut right_vec: Vec<(String, UnifiedNode<'_>)> = right_entries;
            // Both vectors are already sorted in raw UTF-8 byte order; use swap_remove-free indexing via Drain/Option.
            let mut left_opts: Vec<Option<(String, UnifiedNode<'_>)>> =
                left_vec.drain(..).map(Some).collect();
            let mut right_opts: Vec<Option<(String, UnifiedNode<'_>)>> =
                right_vec.drain(..).map(Some).collect();

            while li < left_opts.len() && ri < right_opts.len() {
                let lname = &left_opts[li].as_ref().unwrap().0;
                let rname = &right_opts[ri].as_ref().unwrap().0;
                match lname.as_bytes().cmp(rname.as_bytes()) {
                    std::cmp::Ordering::Less => {
                        let (name, lnode) = left_opts[li].take().unwrap();
                        let child_path = join_rel(rel_path, &name);
                        self.collect_removed_node(left_side, lnode, &child_path)?;
                        li += 1;
                    }
                    std::cmp::Ordering::Greater => {
                        let (name, rnode) = right_opts[ri].take().unwrap();
                        let child_path = join_rel(rel_path, &name);
                        self.collect_added_node(right_side, rnode, &child_path)?;
                        ri += 1;
                    }
                    std::cmp::Ordering::Equal => {
                        let (name, lnode) = left_opts[li].take().unwrap();
                        let (_, rnode) = right_opts[ri].take().unwrap();
                        let child_path = join_rel(rel_path, &name);
                        self.diff_nodes(left_side, right_side, lnode, rnode, &child_path)?;
                        li += 1;
                        ri += 1;
                    }
                }
            }
            while li < left_opts.len() {
                let (name, lnode) = left_opts[li].take().unwrap();
                let child_path = join_rel(rel_path, &name);
                self.collect_removed_node(left_side, lnode, &child_path)?;
                li += 1;
            }
            while ri < right_opts.len() {
                let (name, rnode) = right_opts[ri].take().unwrap();
                let child_path = join_rel(rel_path, &name);
                self.collect_added_node(right_side, rnode, &child_path)?;
                ri += 1;
            }
            return Ok(());
        }

        // Both files
        if left.kind_label() == "file" {
            let (lexec, lsize, ldig) = match left {
                UnifiedNode::StoredFile {
                    executable,
                    size,
                    file_digest,
                } => (executable, size, file_digest),
                UnifiedNode::Live(LiveNode::File {
                    executable,
                    size,
                    file_digest,
                    ..
                }) => (*executable, *size, *file_digest),
                _ => unreachable!(),
            };
            let (rexec, rsize, rdig) = match right {
                UnifiedNode::StoredFile {
                    executable,
                    size,
                    file_digest,
                } => (executable, size, file_digest),
                UnifiedNode::Live(LiveNode::File {
                    executable,
                    size,
                    file_digest,
                    ..
                }) => (*executable, *size, *file_digest),
                _ => unreachable!(),
            };

            let display_path = if rel_path.is_empty() {
                ".".to_owned()
            } else {
                rel_path.to_owned()
            };

            if ldig == rdig {
                if lexec != rexec {
                    let kind = if self.exec_observable {
                        DiffChangeKind::ModifiedExecutable
                    } else {
                        DiffChangeKind::ExecutableUnobservable
                    };
                    self.changes.push(DiffChange {
                        path: display_path,
                        kind,
                        left_kind: Some("file"),
                        right_kind: Some("file"),
                        left_size: Some(lsize),
                        right_size: Some(rsize),
                        left_executable: Some(lexec),
                        right_executable: Some(rexec),
                        executable_changed: Some(true),
                        left_digest: Some(ldig.to_canonical()),
                        right_digest: Some(rdig.to_canonical()),
                        left_target: None,
                        right_target: None,
                        side: None,
                        non_canonical_reason: None,
                        detail: if !self.exec_observable {
                            Some(
                                "content matches; host filesystem does not store POSIX executable mode bits"
                                    .to_owned(),
                            )
                        } else {
                            None
                        },
                        chunk_delta: None,
                    });
                }
                return Ok(());
            }

            self.mod_left_bytes = self.mod_left_bytes.saturating_add(lsize);
            self.mod_right_bytes = self.mod_right_bytes.saturating_add(rsize);
            let idx = self.changes.len();
            self.changes.push(DiffChange {
                path: display_path,
                kind: DiffChangeKind::ModifiedContent,
                left_kind: Some("file"),
                right_kind: Some("file"),
                left_size: Some(lsize),
                right_size: Some(rsize),
                left_executable: Some(lexec),
                right_executable: Some(rexec),
                executable_changed: Some(self.exec_observable && lexec != rexec),
                left_digest: Some(ldig.to_canonical()),
                right_digest: Some(rdig.to_canonical()),
                left_target: None,
                right_target: None,
                side: None,
                non_canonical_reason: None,
                detail: None,
                chunk_delta: None,
            });
            self.chunk_items.push(ChunkTrackingItem {
                change_idx: idx,
                left_file_digest: (lsize > 0).then_some(ldig),
                right_file_digest: (rsize > 0).then_some(rdig),
            });
            return Ok(());
        }

        // Both symlinks
        let ltarget = match left {
            UnifiedNode::StoredSymlink(t) => t,
            UnifiedNode::Live(LiveNode::Symlink { target }) => target.clone(),
            _ => unreachable!(),
        };
        let rtarget = match right {
            UnifiedNode::StoredSymlink(t) => t,
            UnifiedNode::Live(LiveNode::Symlink { target }) => target.clone(),
            _ => unreachable!(),
        };
        if ltarget != rtarget {
            self.changes.push(DiffChange {
                path: if rel_path.is_empty() {
                    ".".to_owned()
                } else {
                    rel_path.to_owned()
                },
                kind: DiffChangeKind::ModifiedSymlink,
                left_kind: Some("symlink"),
                right_kind: Some("symlink"),
                left_size: None,
                right_size: None,
                left_executable: None,
                right_executable: None,
                executable_changed: None,
                left_digest: None,
                right_digest: None,
                left_target: Some(ltarget),
                right_target: Some(rtarget),
                side: None,
                non_canonical_reason: None,
                detail: None,
                chunk_delta: None,
            });
        }
        Ok(())
    }
}

fn join_rel(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}/{name}")
    }
}

fn list_dir_children<'a>(
    side: &UnifiedSide<'a>,
    node: UnifiedNode<'a>,
) -> Result<Vec<(String, UnifiedNode<'a>)>> {
    match node {
        UnifiedNode::StoredDir(td) => {
            let UnifiedSide::Stored { cat, .. } = side else {
                unreachable!();
            };
            let tree = cat.get_tree(td)?.ok_or_else(|| {
                LoomError::CatalogIntegrity(format!("missing Tree object {}", td.to_canonical()))
            })?;
            Ok(tree
                .entries
                .into_iter()
                .map(|e| {
                    let un = match e.kind {
                        TreeEntryKind::Directory { tree_digest } => {
                            UnifiedNode::StoredDir(tree_digest)
                        }
                        TreeEntryKind::File {
                            executable,
                            size,
                            file_digest,
                        } => UnifiedNode::StoredFile {
                            executable,
                            size,
                            file_digest,
                        },
                        TreeEntryKind::Symlink { target } => UnifiedNode::StoredSymlink(target),
                    };
                    (e.name, un)
                })
                .collect())
        }
        UnifiedNode::Live(LiveNode::Dir { entries, .. }) => Ok(entries
            .iter()
            .map(|(k, v)| (k.clone(), UnifiedNode::Live(v)))
            .collect()),
        _ => Ok(Vec::new()),
    }
}

/// Collect distinct `(ChunkDigest -> length)` and sorted profile IDs for a stored endpoint
/// strictly from `catalog.sqlite` (zero `chunks/` blob reads!).
fn collect_stored_chunk_set(
    cat: &Catalog,
    snapshot_id: Option<&SnapshotId>,
    entry: &ResolvedSubpathEntry,
    is_full_root: bool,
) -> Result<(HashMap<ChunkDigest, u64>, Vec<u32>)> {
    if is_full_root && let Some(sid) = snapshot_id {
        let mut chunks: HashMap<ChunkDigest, u64> = HashMap::new();
        let mut profiles: BTreeSet<u32> = BTreeSet::new();

        let mut stmt = cat
            .conn()
            .prepare(
                "SELECT DISTINCT mc.chunk_digest, mc.length
                 FROM snapshot_maps sm
                 JOIN map_chunks mc ON mc.map_digest = sm.map_digest
                 WHERE sm.snapshot_id = ?1",
            )
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        let rows = stmt
            .query_map(params![sid.as_str()], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?))
            })
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        for row in rows {
            let (raw, len) = row.map_err(|e| LoomError::Catalog(e.to_string()))?;
            let arr: [u8; 32] = raw.try_into().map_err(|_| {
                LoomError::CatalogIntegrity("invalid chunk_digest length in map_chunks".to_owned())
            })?;
            chunks.insert(ChunkDigest(arr), len.max(0) as u64);
        }

        let mut pstmt = cat
            .conn()
            .prepare(
                "SELECT DISTINCT cmi.profile_id
                 FROM snapshot_maps sm
                 JOIN chunk_map_index cmi ON cmi.map_digest = sm.map_digest
                 WHERE sm.snapshot_id = ?1",
            )
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        let prows = pstmt
            .query_map(params![sid.as_str()], |r| r.get::<_, u32>(0))
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        for p in prows {
            profiles.insert(p.map_err(|e| LoomError::Catalog(e.to_string()))?);
        }

        return Ok((chunks, profiles.into_iter().collect()));
    }

    // Subtree or bare TreeDigest: collect file digests within the compared entry.
    let mut file_digests: HashSet<FileDigest> = HashSet::new();
    match entry {
        ResolvedSubpathEntry::Directory { tree_digest } => {
            fn walk(
                cat: &Catalog,
                td: TreeDigest,
                out: &mut HashSet<FileDigest>,
                seen_trees: &mut HashSet<TreeDigest>,
            ) -> Result<()> {
                if !seen_trees.insert(td) {
                    return Ok(());
                }
                let tree = cat.get_tree(td)?.ok_or_else(|| {
                    LoomError::CatalogIntegrity(format!("missing Tree object {}", td.to_canonical()))
                })?;
                for e in tree.entries {
                    match e.kind {
                        TreeEntryKind::Directory { tree_digest } => {
                            walk(cat, tree_digest, out, seen_trees)?;
                        }
                        TreeEntryKind::File {
                            size, file_digest, ..
                        } if size > 0 => {
                            out.insert(file_digest);
                        }
                        _ => {}
                    }
                }
                Ok(())
            }
            walk(cat, *tree_digest, &mut file_digests, &mut HashSet::new())?;
        }
        ResolvedSubpathEntry::File {
            size, file_digest, ..
        } if *size > 0 => {
            file_digests.insert(*file_digest);
        }
        _ => {}
    }

    let mut chunks: HashMap<ChunkDigest, u64> = HashMap::new();
    let mut profiles: BTreeSet<u32> = BTreeSet::new();
    for fd in file_digests {
        let (_md, cm) = lookup_file_chunk_map_ro(cat, snapshot_id, fd)?;
        profiles.insert(cm.profile_id);
        for c in cm.chunks {
            chunks.insert(c.chunk_digest, u64::from(c.length));
        }
    }
    Ok((chunks, profiles.into_iter().collect()))
}

fn build_file_chunk_delta(
    right_cm: &ChunkMap,
    left_same_file_chunks: &HashSet<ChunkDigest>,
    left_all_chunks: &HashMap<ChunkDigest, u64>,
) -> FileChunkDelta {
    let mut offset: u64 = 0;
    let mut new_bytes: u64 = 0;
    let mut reused_bytes: u64 = 0;
    let mut new_chunks: usize = 0;
    let mut reused_chunks: usize = 0;
    let mut entries = Vec::with_capacity(right_cm.chunks.len());

    for c in &right_cm.chunks {
        let reuse = if left_same_file_chunks.contains(&c.chunk_digest) {
            reused_bytes += u64::from(c.length);
            reused_chunks += 1;
            ChunkReuseStatus::ReusedSameFile
        } else if left_all_chunks.contains_key(&c.chunk_digest) {
            reused_bytes += u64::from(c.length);
            reused_chunks += 1;
            ChunkReuseStatus::ReusedOtherFile
        } else {
            new_bytes += u64::from(c.length);
            new_chunks += 1;
            ChunkReuseStatus::New
        };
        entries.push(FileChunkEntryDelta {
            offset,
            length: c.length,
            chunk_digest: c.chunk_digest.to_canonical(),
            reuse,
        });
        offset = offset.saturating_add(u64::from(c.length));
    }

    FileChunkDelta {
        profile_id: right_cm.profile_id,
        new_chunk_bytes: new_bytes,
        reused_chunk_bytes: reused_bytes,
        new_chunks,
        reused_chunks,
        chunks: entries,
    }
}

fn summarize_chunk_sets(
    left: &HashMap<ChunkDigest, u64>,
    right: &HashMap<ChunkDigest, u64>,
    left_profiles: Vec<u32>,
    right_profiles: Vec<u32>,
    warnings: &WarningCollector,
) -> ChunkDiffSummary {
    if !left_profiles.is_empty()
        && !right_profiles.is_empty()
        && left_profiles != right_profiles
    {
        warnings.push(LoomWarning::MixedChunkProfiles {
            left_profiles: left_profiles.clone(),
            right_profiles: right_profiles.clone(),
        });
    }

    let mut new_bytes = 0u64;
    let mut new_chunks = 0usize;
    let mut reused_bytes = 0u64;
    let mut reused_chunks = 0usize;
    for (cd, &len) in right {
        if left.contains_key(cd) {
            reused_bytes = reused_bytes.saturating_add(len);
            reused_chunks += 1;
        } else {
            new_bytes = new_bytes.saturating_add(len);
            new_chunks += 1;
        }
    }
    let mut removed_bytes = 0u64;
    let mut removed_chunks = 0usize;
    for (cd, &len) in left {
        if !right.contains_key(cd) {
            removed_bytes = removed_bytes.saturating_add(len);
            removed_chunks += 1;
        }
    }
    ChunkDiffSummary {
        new_chunk_bytes: new_bytes,
        reused_chunk_bytes: reused_bytes,
        removed_chunk_bytes: removed_bytes,
        new_chunks,
        reused_chunks,
        removed_chunks,
        left_profile_ids: left_profiles,
        right_profile_ids: right_profiles,
    }
}

fn resolved_subpath_to_unified(entry: &ResolvedSubpathEntry) -> UnifiedNode<'static> {
    match entry {
        ResolvedSubpathEntry::Directory { tree_digest } => UnifiedNode::StoredDir(*tree_digest),
        ResolvedSubpathEntry::File {
            executable,
            size,
            file_digest,
            ..
        } => UnifiedNode::StoredFile {
            executable: *executable,
            size: *size,
            file_digest: *file_digest,
        },
        ResolvedSubpathEntry::Symlink { target, .. } => UnifiedNode::StoredSymlink(target.clone()),
    }
}

pub fn inspect_diff(
    paths: &StorePaths,
    raw_left: &str,
    raw_right: &str,
    opts: &DiffOptions,
    warnings: &WarningCollector,
) -> Result<InspectionOutcome<DiffReport>> {
    let left_target = DiffTarget::parse(raw_left)?;
    let right_target = DiffTarget::parse(raw_right)?;

    let needs_store = matches!(left_target, DiffTarget::Stored(_))
        || matches!(right_target, DiffTarget::Stored(_));
    let start_dir = match &opts.start_dir {
        Some(d) => d.clone(),
        None => std::env::current_dir()?,
    };

    // Live-vs-live NEVER opens `~/.loom/store`!
    let store_ctx = if needs_store {
        Some(open_ro_context(paths)?)
    } else {
        None
    };

    enum LoadedEndpoint {
        Stored {
            resolved: Box<ResolvedStoredRef>,
            entry: ResolvedSubpathEntry,
            endpoint: DiffEndpoint,
        },
        Live {
            snapshot: LiveTreeSnapshot,
            endpoint: DiffEndpoint,
        },
    }

    let load_endpoint = |raw: &str, target: DiffTarget| -> Result<LoadedEndpoint> {
        match target {
            DiffTarget::Stored(_) => {
                let (state, _, _) = store_ctx.as_ref().expect("store opened");
                let resolved = resolve_ref_readonly(
                    paths,
                    state,
                    raw,
                    opts.manifest_path.as_deref(),
                    &start_dir,
                )?;
                let cat = require_cached_catalog(paths, state, &resolved)?;
                let entry = resolve_subpath_readonly(
                    cat,
                    resolved.root_tree_digest,
                    &resolved.parsed.subpath,
                )?;
                let digest_obs = match &entry {
                    ResolvedSubpathEntry::Directory { tree_digest } => Observation::observed(
                        tree_digest.to_canonical(),
                        ObservationSource::CatalogIndex,
                    ),
                    ResolvedSubpathEntry::File { file_digest, .. } => Observation::observed(
                        file_digest.to_canonical(),
                        ObservationSource::CatalogIndex,
                    ),
                    ResolvedSubpathEntry::Symlink { .. } => {
                        Observation::skipped("symlink subpath has no standalone TreeDigest")
                    }
                };
                let subpath = (!resolved.parsed.subpath.is_empty())
                    .then(|| resolved.parsed.subpath.join("/"));
                let endpoint = DiffEndpoint {
                    kind: DiffEndpointKind::Stored,
                    input: raw.to_owned(),
                    path: None,
                    subpath,
                    tree_digest: digest_obs,
                    snapshot_id: resolved
                        .snapshot
                        .as_ref()
                        .map(|s| s.snapshot_id.to_string()),
                    executable_bits: Observation::observed(true, ObservationSource::CatalogIndex),
                    host_metadata: None,
                };
                Ok(LoadedEndpoint::Stored {
                    resolved: Box::new(resolved),
                    entry,
                    endpoint,
                })
            }
            DiffTarget::LivePath(p) => {
                let snap = build_live_tree_readonly_from(&p, &start_dir)?;
                let tree_digest = match snap.canonical_root_digest() {
                    Some(td) => {
                        Observation::observed(td.to_canonical(), ObservationSource::DiskWalk)
                    }
                    None => Observation::not_tested(
                        "live directory contains non-canonical entries; no RFC 0001 TreeDigest exists",
                    ),
                };
                let endpoint = DiffEndpoint {
                    kind: DiffEndpointKind::LiveDirectory,
                    input: raw.to_owned(),
                    path: Some(snap.abs_root.to_string_lossy().into_owned()),
                    subpath: None,
                    tree_digest,
                    snapshot_id: None,
                    executable_bits: live_exec_observation(),
                    host_metadata: Some(Observation::not_tested(
                        "logical tree diff compares RFC 0001 canonical identity only",
                    )),
                };
                Ok(LoadedEndpoint::Live {
                    snapshot: snap,
                    endpoint,
                })
            }
        }
    };

    let left_loaded = load_endpoint(raw_left, left_target)?;
    let right_loaded = load_endpoint(raw_right, right_target)?;

    let (left_endpoint, right_endpoint) = match (&left_loaded, &right_loaded) {
        (LoadedEndpoint::Stored { endpoint: l, .. } | LoadedEndpoint::Live { endpoint: l, .. },
         LoadedEndpoint::Stored { endpoint: r, .. } | LoadedEndpoint::Live { endpoint: r, .. }) => {
            (l.clone(), r.clone())
        }
    };

    let exec_obs = exec_bits_observable(&left_endpoint.executable_bits, &right_endpoint.executable_bits);
    let mut collector = DiffCollector::new(exec_obs);

    let cat_ref: Option<&Catalog> = store_ctx.as_ref().and_then(|(s, _, _)| match s {
        StoreOpenState::Ready(ro) => Some(&ro.catalog),
        _ => None,
    });

    let left_side = match &left_loaded {
        LoadedEndpoint::Stored { .. } => UnifiedSide::Stored {
            cat: cat_ref.expect("ready catalog"),
        },
        LoadedEndpoint::Live { .. } => UnifiedSide::Live,
    };
    let right_side = match &right_loaded {
        LoadedEndpoint::Stored { .. } => UnifiedSide::Stored {
            cat: cat_ref.expect("ready catalog"),
        },
        LoadedEndpoint::Live { .. } => UnifiedSide::Live,
    };

    let left_node = match &left_loaded {
        LoadedEndpoint::Stored { entry, .. } => resolved_subpath_to_unified(entry),
        LoadedEndpoint::Live { snapshot, .. } => UnifiedNode::Live(&snapshot.root),
    };
    let right_node = match &right_loaded {
        LoadedEndpoint::Stored { entry, .. } => resolved_subpath_to_unified(entry),
        LoadedEndpoint::Live { snapshot, .. } => UnifiedNode::Live(&snapshot.root),
    };

    collector.diff_nodes(&left_side, &right_side, left_node, right_node, "")?;

    // Append structured non-canonical items from any live side(s).
    if let LoadedEndpoint::Live { snapshot, .. } = &left_loaded {
        for nc in &snapshot.non_canonical {
            collector.changes.push(DiffChange {
                path: nc.rel_path.clone(),
                kind: DiffChangeKind::NonCanonical,
                left_kind: None,
                right_kind: None,
                left_size: None,
                right_size: None,
                left_executable: None,
                right_executable: None,
                executable_changed: None,
                left_digest: None,
                right_digest: None,
                left_target: None,
                right_target: None,
                side: Some("left"),
                non_canonical_reason: Some(nc.reason),
                detail: Some(nc.detail.clone()),
                chunk_delta: None,
            });
        }
    }
    if let LoadedEndpoint::Live { snapshot, .. } = &right_loaded {
        for nc in &snapshot.non_canonical {
            collector.changes.push(DiffChange {
                path: nc.rel_path.clone(),
                kind: DiffChangeKind::NonCanonical,
                left_kind: None,
                right_kind: None,
                left_size: None,
                right_size: None,
                left_executable: None,
                right_executable: None,
                executable_changed: None,
                left_digest: None,
                right_digest: None,
                left_target: None,
                right_target: None,
                side: Some("right"),
                non_canonical_reason: Some(nc.reason),
                detail: Some(nc.detail.clone()),
                chunk_delta: None,
            });
        }
    }

    // Compute FastCDC chunk summary and optional per-file `--chunks` breakdown.
    let chunks_obs = match (&left_loaded, &right_loaded) {
        (
            LoadedEndpoint::Stored {
                resolved: lr,
                entry: le,
                ..
            },
            LoadedEndpoint::Stored {
                resolved: rr,
                entry: re,
                ..
            },
        ) => {
            let cat = cat_ref.expect("ready catalog");
            let l_sid = lr.snapshot.as_ref().map(|s| &s.snapshot_id);
            let r_sid = rr.snapshot.as_ref().map(|s| &s.snapshot_id);
            let (l_chunks, l_profs) =
                collect_stored_chunk_set(cat, l_sid, le, lr.parsed.subpath.is_empty())?;
            let (r_chunks, r_profs) =
                collect_stored_chunk_set(cat, r_sid, re, rr.parsed.subpath.is_empty())?;
            let summary = summarize_chunk_sets(&l_chunks, &r_chunks, l_profs, r_profs, warnings);

            if opts.chunks {
                for item in &collector.chunk_items {
                    if let Some(rfd) = item.right_file_digest {
                        let (_, r_cm) = lookup_file_chunk_map_ro(cat, r_sid, rfd)?;
                        let left_same: HashSet<ChunkDigest> = match item.left_file_digest {
                            Some(lfd) => {
                                let (_, l_cm) = lookup_file_chunk_map_ro(cat, l_sid, lfd)?;
                                l_cm.chunks.into_iter().map(|c| c.chunk_digest).collect()
                            }
                            None => HashSet::new(),
                        };
                        collector.changes[item.change_idx].chunk_delta =
                            Some(build_file_chunk_delta(&r_cm, &left_same, &l_chunks));
                    }
                }
            }
            Observation::observed(summary, ObservationSource::CatalogIndex)
        }
        _ if !opts.chunks => Observation::skipped(
            "pass --chunks to compute in-memory FastCDC chunk reuse for modified live files",
        ),
        (
            LoadedEndpoint::Stored {
                resolved: lr,
                entry: le,
                ..
            },
            LoadedEndpoint::Live { snapshot: rsnap, .. },
        ) => {
            let cat = cat_ref.expect("ready catalog");
            let l_sid = lr.snapshot.as_ref().map(|s| &s.snapshot_id);
            let (l_chunks, l_profs) =
                collect_stored_chunk_set(cat, l_sid, le, lr.parsed.subpath.is_empty())?;
            let stored_file_digests = collect_stored_file_digests(cat, l_sid, le, lr.parsed.subpath.is_empty())?;
            let mut r_chunks: HashMap<ChunkDigest, u64> = HashMap::new();
            let mut r_profs: BTreeSet<u32> = BTreeSet::new();
            let mut r_maps_by_path: HashMap<String, ChunkMap> = HashMap::new();
            collect_live_chunks_against_stored(
                cat,
                l_sid,
                &stored_file_digests,
                &rsnap.abs_root,
                &rsnap.root,
                "",
                &mut r_chunks,
                &mut r_profs,
                &mut r_maps_by_path,
            )?;
            for item in &collector.chunk_items {
                let path = collector.changes[item.change_idx].path.clone();
                if let Some(r_cm) = r_maps_by_path.get(&path) {
                    let left_same: HashSet<ChunkDigest> = match item.left_file_digest {
                        Some(lfd) => {
                            let (_, l_cm) = lookup_file_chunk_map_ro(cat, l_sid, lfd)?;
                            l_cm.chunks.into_iter().map(|c| c.chunk_digest).collect()
                        }
                        None => HashSet::new(),
                    };
                    collector.changes[item.change_idx].chunk_delta =
                        Some(build_file_chunk_delta(r_cm, &left_same, &l_chunks));
                }
            }
            let summary = summarize_chunk_sets(
                &l_chunks,
                &r_chunks,
                l_profs,
                r_profs.into_iter().collect(),
                warnings,
            );
            Observation::observed(summary, ObservationSource::DiskWalk)
        }
        (
            LoadedEndpoint::Live { snapshot: lsnap, .. },
            LoadedEndpoint::Stored {
                resolved: rr,
                entry: re,
                ..
            },
        ) => {
            let cat = cat_ref.expect("ready catalog");
            let r_sid = rr.snapshot.as_ref().map(|s| &s.snapshot_id);
            let (r_chunks, r_profs) =
                collect_stored_chunk_set(cat, r_sid, re, rr.parsed.subpath.is_empty())?;
            let stored_file_digests = collect_stored_file_digests(cat, r_sid, re, rr.parsed.subpath.is_empty())?;
            let mut l_chunks: HashMap<ChunkDigest, u64> = HashMap::new();
            let mut l_profs: BTreeSet<u32> = BTreeSet::new();
            let mut l_maps_by_path: HashMap<String, ChunkMap> = HashMap::new();
            collect_live_chunks_against_stored(
                cat,
                r_sid,
                &stored_file_digests,
                &lsnap.abs_root,
                &lsnap.root,
                "",
                &mut l_chunks,
                &mut l_profs,
                &mut l_maps_by_path,
            )?;
            for item in &collector.chunk_items {
                if let Some(rfd) = item.right_file_digest {
                    let (_, r_cm) = lookup_file_chunk_map_ro(cat, r_sid, rfd)?;
                    let path = &collector.changes[item.change_idx].path;
                    let left_same: HashSet<ChunkDigest> = l_maps_by_path
                        .get(path)
                        .map(|cm| cm.chunks.iter().map(|c| c.chunk_digest).collect())
                        .unwrap_or_default();
                    collector.changes[item.change_idx].chunk_delta =
                        Some(build_file_chunk_delta(&r_cm, &left_same, &l_chunks));
                }
            }
            let summary = summarize_chunk_sets(
                &l_chunks,
                &r_chunks,
                l_profs.into_iter().collect(),
                r_profs,
                warnings,
            );
            Observation::observed(summary, ObservationSource::DiskWalk)
        }
        (
            LoadedEndpoint::Live { snapshot: lsnap, .. },
            LoadedEndpoint::Live { snapshot: rsnap, .. },
        ) => {
            // Live-vs-live with `--chunks`: chunk all non-empty files in memory (never touching store).
            let mut l_chunks: HashMap<ChunkDigest, u64> = HashMap::new();
            let mut l_profs: BTreeSet<u32> = BTreeSet::new();
            let mut l_by_path: HashMap<String, HashSet<ChunkDigest>> = HashMap::new();
            collect_all_live_chunks(
                &lsnap.abs_root,
                &lsnap.root,
                "",
                &mut l_chunks,
                &mut l_profs,
                &mut l_by_path,
            )?;
            let mut r_chunks: HashMap<ChunkDigest, u64> = HashMap::new();
            let mut r_profs: BTreeSet<u32> = BTreeSet::new();
            let mut r_maps_by_path: HashMap<String, ChunkMap> = HashMap::new();
            collect_all_live_chunk_maps(
                &rsnap.abs_root,
                &rsnap.root,
                "",
                &mut r_chunks,
                &mut r_profs,
                &mut r_maps_by_path,
            )?;
            for item in &collector.chunk_items {
                let path = collector.changes[item.change_idx].path.clone();
                if let Some(r_cm) = r_maps_by_path.get(&path) {
                    let left_same = l_by_path.get(&path).cloned().unwrap_or_default();
                    collector.changes[item.change_idx].chunk_delta =
                        Some(build_file_chunk_delta(r_cm, &left_same, &l_chunks));
                }
            }
            let summary = summarize_chunk_sets(
                &l_chunks,
                &r_chunks,
                l_profs.into_iter().collect(),
                r_profs.into_iter().collect(),
                warnings,
            );
            Observation::observed(summary, ObservationSource::DiskWalk)
        }
    };

    // Sort changes canonically by raw UTF-8 path (tie-breaking on kind/side).
    collector.changes.sort_by(|a, b| {
        a.path
            .as_bytes()
            .cmp(b.path.as_bytes())
            .then_with(|| format!("{:?}", a.kind).cmp(&format!("{:?}", b.kind)))
            .then_with(|| a.side.cmp(&b.side))
    });

    let mut added = 0usize;
    let mut removed = 0usize;
    let mut modified_content = 0usize;
    let mut modified_executable = 0usize;
    let mut modified_symlink = 0usize;
    let mut type_changed = 0usize;
    let mut executable_unobservable = 0usize;
    let mut non_canonical = 0usize;

    for c in &collector.changes {
        match c.kind {
            DiffChangeKind::Added => added += 1,
            DiffChangeKind::Removed => removed += 1,
            DiffChangeKind::ModifiedContent => modified_content += 1,
            DiffChangeKind::ModifiedExecutable => modified_executable += 1,
            DiffChangeKind::ModifiedSymlink => modified_symlink += 1,
            DiffChangeKind::TypeChanged => type_changed += 1,
            DiffChangeKind::ExecutableUnobservable => executable_unobservable += 1,
            DiffChangeKind::NonCanonical => non_canonical += 1,
        }
    }

    let content_identical = added == 0
        && removed == 0
        && modified_content == 0
        && modified_executable == 0
        && modified_symlink == 0
        && type_changed == 0
        && non_canonical == 0;
    let identical = content_identical && executable_unobservable == 0;

    let net_delta = (collector.added_bytes as i128 + collector.mod_right_bytes as i128)
        - (collector.removed_bytes as i128 + collector.mod_left_bytes as i128);

    let summary = DiffSummary {
        added,
        removed,
        modified_content,
        modified_executable,
        modified_symlink,
        type_changed,
        executable_unobservable,
        non_canonical,
        added_logical_bytes: collector.added_bytes,
        removed_logical_bytes: collector.removed_bytes,
        modified_left_logical_bytes: collector.mod_left_bytes,
        modified_right_logical_bytes: collector.mod_right_bytes,
        net_logical_bytes_delta: net_delta,
        chunks: chunks_obs,
    };

    Ok(InspectionOutcome::new(
        DiffReport {
            store: store_ctx.map(|(_, s, _)| s),
            left: left_endpoint,
            right: right_endpoint,
            identical,
            content_identical,
            folded_subtrees: collector.folded_subtrees,
            summary,
            changes: collector.changes,
        },
        warnings.drain_sorted(),
    ))
}

fn collect_stored_file_digests(
    cat: &Catalog,
    snapshot_id: Option<&SnapshotId>,
    entry: &ResolvedSubpathEntry,
    is_full_root: bool,
) -> Result<HashSet<FileDigest>> {
    if is_full_root && let Some(sid) = snapshot_id {
        let mut out = HashSet::new();
        let mut stmt = cat
            .conn()
            .prepare("SELECT file_digest FROM snapshot_maps WHERE snapshot_id = ?1")
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        let rows = stmt
            .query_map(params![sid.as_str()], |r| r.get::<_, Vec<u8>>(0))
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        for row in rows {
            let raw = row.map_err(|e| LoomError::Catalog(e.to_string()))?;
            let arr: [u8; 32] = raw.try_into().map_err(|_| {
                LoomError::CatalogIntegrity("invalid file_digest length in snapshot_maps".to_owned())
            })?;
            out.insert(FileDigest(arr));
        }
        return Ok(out);
    }

    let mut out = HashSet::new();
    match entry {
        ResolvedSubpathEntry::Directory { tree_digest } => {
            fn walk(
                cat: &Catalog,
                td: TreeDigest,
                out: &mut HashSet<FileDigest>,
                seen: &mut HashSet<TreeDigest>,
            ) -> Result<()> {
                if !seen.insert(td) {
                    return Ok(());
                }
                let tree = cat.get_tree(td)?.ok_or_else(|| {
                    LoomError::CatalogIntegrity(format!("missing Tree object {}", td.to_canonical()))
                })?;
                for e in tree.entries {
                    match e.kind {
                        TreeEntryKind::Directory { tree_digest } => {
                            walk(cat, tree_digest, out, seen)?;
                        }
                        TreeEntryKind::File {
                            size, file_digest, ..
                        } if size > 0 => {
                            out.insert(file_digest);
                        }
                        _ => {}
                    }
                }
                Ok(())
            }
            walk(cat, *tree_digest, &mut out, &mut HashSet::new())?;
        }
        ResolvedSubpathEntry::File {
            size, file_digest, ..
        } if *size > 0 => {
            out.insert(*file_digest);
        }
        _ => {}
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn collect_live_chunks_against_stored(
    cat: &Catalog,
    stored_sid: Option<&SnapshotId>,
    stored_file_digests: &HashSet<FileDigest>,
    abs_root: &Path,
    node: &LiveNode,
    prefix: &str,
    out_chunks: &mut HashMap<ChunkDigest, u64>,
    out_profiles: &mut BTreeSet<u32>,
    maps_by_path: &mut HashMap<String, ChunkMap>,
) -> Result<()> {
    match node {
        LiveNode::Dir { entries, .. } => {
            for (name, child) in entries {
                let rel = join_rel(prefix, name);
                collect_live_chunks_against_stored(
                    cat,
                    stored_sid,
                    stored_file_digests,
                    abs_root,
                    child,
                    &rel,
                    out_chunks,
                    out_profiles,
                    maps_by_path,
                )?;
            }
        }
        LiveNode::File {
            abs_path,
            size,
            file_digest,
            ..
        } if *size > 0 => {
            let cm = if stored_file_digests.contains(file_digest) {
                let (_, stored_cm) = lookup_file_chunk_map_ro(cat, stored_sid, *file_digest)?;
                stored_cm
            } else {
                chunk_live_file_with_quiescence(abs_root, abs_path, *size, *file_digest)?
            };
            out_profiles.insert(cm.profile_id);
            for c in &cm.chunks {
                out_chunks.insert(c.chunk_digest, u64::from(c.length));
            }
            maps_by_path.insert(prefix.to_owned(), cm);
        }
        _ => {}
    }
    Ok(())
}

fn collect_all_live_chunks(
    abs_root: &Path,
    node: &LiveNode,
    prefix: &str,
    out_chunks: &mut HashMap<ChunkDigest, u64>,
    out_profiles: &mut BTreeSet<u32>,
    by_path: &mut HashMap<String, HashSet<ChunkDigest>>,
) -> Result<()> {
    match node {
        LiveNode::Dir { entries, .. } => {
            for (name, child) in entries {
                let rel = join_rel(prefix, name);
                collect_all_live_chunks(abs_root, child, &rel, out_chunks, out_profiles, by_path)?;
            }
        }
        LiveNode::File {
            abs_path,
            size,
            file_digest,
            ..
        } if *size > 0 => {
            let cm = chunk_live_file_with_quiescence(abs_root, abs_path, *size, *file_digest)?;
            out_profiles.insert(cm.profile_id);
            let mut set = HashSet::new();
            for c in cm.chunks {
                out_chunks.insert(c.chunk_digest, u64::from(c.length));
                set.insert(c.chunk_digest);
            }
            by_path.insert(prefix.to_owned(), set);
        }
        _ => {}
    }
    Ok(())
}

fn collect_all_live_chunk_maps(
    abs_root: &Path,
    node: &LiveNode,
    prefix: &str,
    out_chunks: &mut HashMap<ChunkDigest, u64>,
    out_profiles: &mut BTreeSet<u32>,
    by_path: &mut HashMap<String, ChunkMap>,
) -> Result<()> {
    match node {
        LiveNode::Dir { entries, .. } => {
            for (name, child) in entries {
                let rel = join_rel(prefix, name);
                collect_all_live_chunk_maps(
                    abs_root,
                    child,
                    &rel,
                    out_chunks,
                    out_profiles,
                    by_path,
                )?;
            }
        }
        LiveNode::File {
            abs_path,
            size,
            file_digest,
            ..
        } if *size > 0 => {
            let cm = chunk_live_file_with_quiescence(abs_root, abs_path, *size, *file_digest)?;
            out_profiles.insert(cm.profile_id);
            for c in &cm.chunks {
                out_chunks.insert(c.chunk_digest, u64::from(c.length));
            }
            by_path.insert(prefix.to_owned(), cm);
        }
        _ => {}
    }
    Ok(())
}
