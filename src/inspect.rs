use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension, params};
use serde::Serialize;

use crate::accounting::{
    AnalysisOptions, CacheBand, ChunkPartition, CleanupPreview, DEFAULT_MAX_INCIDENCE_COLUMNS,
    IncidenceMatrix, RetentionAnalysis, RootId, UnreadableJournalSummary, UsageFreshness,
    WorkspaceStorageAccounting, compute_workspace_storage_accounting, summarize_unreadable_journal,
};
use crate::blob::{BlobStore, LooseBlobStore};
use crate::catalog::{Catalog, CatalogReadMode, StoreOpenState, StorePaths, open_store_readonly};
use crate::diag::{InspectionOutcome, LoomWarning, WarningCollector};
use crate::error::{ErrorDetail, LoomError, Result};
use crate::journal::{list_journal_files, read_journal_file};
use crate::ops::{VerifyReport, unpin_artifact, verify_catalog_locked};
use crate::recipe::{
    LoomConfig, LoomLock, LoomManifest, RECIPE_SCHEMA_V1, WorkspaceLocation, discover_workspace,
};
use crate::retention::{
    ExtendedGcReport, GcOptions, WorkspaceLockState, gc_three_tier, run_three_tier_gc_locked,
};
use crate::sync::{RecoveryAction, ack_manual_recovery, recover_command};
use crate::wire::{ChunkDigest, SnapshotId, TreeDigest};

pub const JSON_SCHEMA_VERSION: u32 = 1;

/// Authoritative observation status for any inspectable field (RFC 0005 §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationStatus {
    Observed,
    Estimated,
    Unreadable,
    Skipped,
    NotTested,
}

/// Source used to produce an observed or estimated value (RFC 0005 §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationSource {
    CatalogIndex,
    DiskWalk,
    Lockfile,
    Manifest,
    Journal,
}

/// Typed observation wrapper preventing fabricated zeroes/falses when a source is
/// unread, skipped, estimated, or untested (RFC 0005 §2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Observation<T> {
    pub status: ObservationStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<ObservationSource>,
}

impl<T> Observation<T> {
    pub fn observed(value: T, source: ObservationSource) -> Self {
        Self {
            status: ObservationStatus::Observed,
            value: Some(value),
            reason: None,
            source: Some(source),
        }
    }

    pub fn observed_plain(value: T) -> Self {
        Self {
            status: ObservationStatus::Observed,
            value: Some(value),
            reason: None,
            source: None,
        }
    }

    pub fn estimated(value: T, source: ObservationSource, reason: impl Into<String>) -> Self {
        Self {
            status: ObservationStatus::Estimated,
            value: Some(value),
            reason: Some(reason.into()),
            source: Some(source),
        }
    }

    pub fn unreadable(reason: impl Into<String>) -> Self {
        Self {
            status: ObservationStatus::Unreadable,
            value: None,
            reason: Some(reason.into()),
            source: None,
        }
    }

    pub fn skipped(reason: impl Into<String>) -> Self {
        Self {
            status: ObservationStatus::Skipped,
            value: None,
            reason: Some(reason.into()),
            source: None,
        }
    }

    pub fn not_tested(reason: impl Into<String>) -> Self {
        Self {
            status: ObservationStatus::NotTested,
            value: None,
            reason: Some(reason.into()),
            source: None,
        }
    }
}

/// Observation marker without an inner value (for status-only records such as lockfile checks).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatusObservation {
    pub status: ObservationStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Single versioned JSON envelope emitted on `stdout` under `--json` (RFC 0005 §5).
#[derive(Debug, Clone, Serialize)]
pub struct JsonEnvelope<T: Serialize> {
    pub schema_version: u32,
    pub ok: bool,
    pub command: String,
    pub data: Option<T>,
    pub warnings: Vec<LoomWarning>,
    pub error: Option<ErrorDetail>,
}

impl<T: Serialize> JsonEnvelope<T> {
    pub fn ok(command: impl Into<String>, outcome: InspectionOutcome<T>) -> Self {
        Self {
            schema_version: JSON_SCHEMA_VERSION,
            ok: true,
            command: command.into(),
            data: Some(outcome.data),
            warnings: outcome.warnings,
            error: None,
        }
    }

    pub fn err(
        command: impl Into<String>,
        data: Option<T>,
        warnings: Vec<LoomWarning>,
        err: &LoomError,
    ) -> Self {
        Self {
            schema_version: JSON_SCHEMA_VERSION,
            ok: false,
            command: command.into(),
            data,
            warnings,
            error: Some(err.to_error_detail()),
        }
    }
}

/// Store-level open state and configuration summary shared by every report (RFC 0005 §1).
#[derive(Debug, Clone, Serialize)]
pub struct StoreSummary {
    pub root: String,
    pub state: &'static str,
    pub state_detail: Option<&'static str>,
    pub schema_version: Option<i32>,
    pub open_mode: Option<CatalogReadMode>,
    pub cache_budget_bytes: u64,
}

impl StoreSummary {
    pub fn from_open_state(
        paths: &StorePaths,
        state: &StoreOpenState,
        cache_budget_bytes: u64,
    ) -> Self {
        let (state_str, detail) = state.state_strings();
        let (schema_version, open_mode) = match state {
            StoreOpenState::Ready(ro) => (Some(ro.schema_version), Some(ro.open_mode)),
            StoreOpenState::NewerSchemaVersion { found, .. } => (Some(*found), None),
            StoreOpenState::UninitializedSchema => (Some(0), None),
            _ => (None, None),
        };
        Self {
            root: paths.root.to_string_lossy().into_owned(),
            state: state_str,
            state_detail: detail,
            schema_version,
            open_mode,
            cache_budget_bytes,
        }
    }
}

// ============================================================================
// `loom status` (RFC 0005 §3, §4, §7)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusScope {
    Workspace,
    StoreSummary,
    Global,
}

#[derive(Debug, Clone)]
pub struct StatusOptions {
    pub all: bool,
    pub manifest_path: Option<PathBuf>,
    pub start_dir: Option<PathBuf>,
    pub reconcile_disk: bool,
    pub max_columns: usize,
}

impl Default for StatusOptions {
    fn default() -> Self {
        Self {
            all: false,
            manifest_path: None,
            start_dir: None,
            reconcile_disk: false,
            max_columns: DEFAULT_MAX_INCIDENCE_COLUMNS,
        }
    }
}

/// Seven-state manifest-vs-lockfile-vs-store drift classification (RFC 0006 §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactDriftState {
    Synced,
    Unregistered,
    NotCached,
    LockfileDrifted,
    Unlocked,
    StaleInLockfile,
    LockfileOnly,
}

impl ArtifactDriftState {
    pub fn human_label(self) -> &'static str {
        match self {
            ArtifactDriftState::Synced => "synced",
            ArtifactDriftState::Unregistered => "unregistered",
            ArtifactDriftState::NotCached => "not cached",
            ArtifactDriftState::LockfileDrifted => "lockfile drifted",
            ArtifactDriftState::Unlocked => "unlocked",
            ArtifactDriftState::StaleInLockfile => "stale in lockfile",
            ArtifactDriftState::LockfileOnly => "lockfile only",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusReport {
    pub scope: StatusScope,
    pub store: StoreSummary,
    pub summary: Option<AggregateStoreSummary>,
    pub workspace: Option<WorkspaceStatus>,
    pub global: Option<GlobalStoreStatus>,
}

/// Concise aggregate store totals without leaking unrelated local paths or pin names.
#[derive(Debug, Clone, Serialize)]
pub struct AggregateStoreSummary {
    pub catalog_chunk_count: usize,
    pub catalog_chunk_bytes: Observation<u64>,
    pub disk_chunk_bytes: Observation<u64>,
    pub tier1_protected_bytes: u64,
    pub tier2_protected_bytes: u64,
    pub tier3_evictable_bytes: u64,
    pub pin_count: usize,
    pub workspace_count: usize,
    pub tier3_snapshot_count: usize,
    pub unreadable_journal_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceStatus {
    pub root_dir: String,
    pub manifest_path: Option<String>,
    pub lockfile_path: Option<String>,
    pub manifest_status: ObservationStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_error: Option<String>,
    pub lockfile_status: ObservationStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lockfile_error: Option<String>,
    pub artifacts: Vec<WorkspaceArtifactStatus>,
    pub storage: WorkspaceStorageAccounting,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceArtifactStatus {
    pub name: String,
    pub drift_state: ArtifactDriftState,
    pub declared_in_manifest: bool,
    pub locked_tree_digest: Option<String>,
    pub recipe_drifted: Option<bool>,
    pub registered_in_store: Observation<bool>,
    pub cached: Observation<bool>,
    pub logical_bytes: Option<u64>,
    pub distinct_chunk_bytes: Option<u64>,
    pub usage: UsageFreshness,
}

#[derive(Debug, Clone, Serialize)]
pub struct GlobalStorageStatus {
    pub catalog_chunk_count: usize,
    pub catalog_chunk_bytes: Observation<u64>,
    pub disk_chunk_count: Observation<usize>,
    pub disk_chunk_bytes: Observation<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreferenced_blob_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreferenced_blob_bytes: Option<u64>,
    pub tier1_protected_bytes: u64,
    pub tier2_protected_bytes: u64,
    pub tier3_evictable_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct GlobalPinEntry {
    pub name: Option<String>,
    pub snapshot_id: String,
    pub state: String,
    pub pinned_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub usage: UsageFreshness,
    pub logical_bytes: u64,
    pub unique_reclaimable_bytes: u64,
    pub partition: ChunkPartition,
}

#[derive(Debug, Clone, Serialize)]
pub struct GlobalWorkspaceEntry {
    pub lockfile_path: String,
    pub observation: StatusObservation,
    pub retention: &'static str,
    pub artifact_count: usize,
    pub stale_artifact_count: usize,
    pub usage: UsageFreshness,
    pub logical_bytes: u64,
    pub unique_reclaimable_bytes: u64,
    pub partition: ChunkPartition,
}

#[derive(Debug, Clone, Serialize)]
pub struct GlobalCacheEntry {
    pub snapshot_id: String,
    pub origin: String,
    pub band: &'static str,
    pub usage: UsageFreshness,
    pub logical_bytes: u64,
    pub unique_reclaimable_bytes: u64,
    pub partition: ChunkPartition,
}

#[derive(Debug, Clone, Serialize)]
pub struct GlobalJournalEntry {
    pub path: String,
    pub op_uuid: Option<String>,
    pub observation: StatusObservation,
}

#[derive(Debug, Clone, Serialize)]
pub struct GlobalStoreStatus {
    pub storage: GlobalStorageStatus,
    pub pins: Vec<GlobalPinEntry>,
    pub workspaces: Vec<GlobalWorkspaceEntry>,
    pub cache: Vec<GlobalCacheEntry>,
    pub journals: Vec<GlobalJournalEntry>,
    pub incidence_matrix: IncidenceMatrix,
}

/// Strictly non-creating, scope-bounded `loom status` inspection (RFC 0005 §3, §4, §7).
pub fn inspect_status(
    paths: &StorePaths,
    opts: &StatusOptions,
    warnings: &WarningCollector,
) -> Result<InspectionOutcome<StatusReport>> {
    let cfg = LoomConfig::load_for_store(&paths.root)?;
    let start_dir = match &opts.start_dir {
        Some(d) => d.clone(),
        None => std::env::current_dir()?,
    };

    // Determine scope before touching global lockfiles so workspace scope never
    // reads unrelated `loom.lock` files on disk (RFC 0005 §4).
    let (scope, workspace_loc) = if opts.all {
        // Still discover enclosing workspace (if any) so the incidence matrix puts it in column 1!
        let focus_ws = discover_workspace(opts.manifest_path.as_deref(), &start_dir).ok().flatten();
        (StatusScope::Global, focus_ws)
    } else if let Some(loc) = discover_workspace(opts.manifest_path.as_deref(), &start_dir)? {
        (StatusScope::Workspace, Some(loc))
    } else {
        (StatusScope::StoreSummary, None)
    };

    let open_state = open_store_readonly(paths)?;
    let store_summary = StoreSummary::from_open_state(paths, &open_state, cfg.cache_budget_bytes);

    if let Some(err) = open_state.into_error(paths) {
        return Err(err);
    }

    let report = match (scope, open_state) {
        (StatusScope::Workspace, StoreOpenState::Absent) => {
            let ws = build_workspace_status(
                workspace_loc.as_ref().expect("workspace scope has location"),
                None,
            )?;
            StatusReport {
                scope: StatusScope::Workspace,
                store: store_summary,
                summary: None,
                workspace: Some(ws),
                global: None,
            }
        }
        (StatusScope::Workspace, StoreOpenState::Ready(ro)) => {
            let ws = build_workspace_status(
                workspace_loc.as_ref().expect("workspace scope has location"),
                Some(&ro.catalog),
            )?;
            StatusReport {
                scope: StatusScope::Workspace,
                store: store_summary,
                summary: None,
                workspace: Some(ws),
                global: None,
            }
        }
        (StatusScope::StoreSummary, StoreOpenState::Absent) => StatusReport {
            scope: StatusScope::StoreSummary,
            store: store_summary,
            summary: Some(AggregateStoreSummary {
                catalog_chunk_count: 0,
                catalog_chunk_bytes: Observation::observed(0, ObservationSource::CatalogIndex),
                disk_chunk_bytes: Observation::skipped(
                    "store is absent; no chunk directory exists on disk",
                ),
                tier1_protected_bytes: 0,
                tier2_protected_bytes: 0,
                tier3_evictable_bytes: 0,
                pin_count: 0,
                workspace_count: 0,
                tier3_snapshot_count: 0,
                unreadable_journal_count: 0,
            }),
            workspace: None,
            global: None,
        },
        (StatusScope::StoreSummary, StoreOpenState::Ready(ro)) => {
            let summary = build_aggregate_summary(paths, &ro.catalog, opts.reconcile_disk)?;
            StatusReport {
                scope: StatusScope::StoreSummary,
                store: store_summary,
                summary: Some(summary),
                workspace: None,
                global: None,
            }
        }
        (StatusScope::Global, StoreOpenState::Absent) => StatusReport {
            scope: StatusScope::Global,
            store: store_summary,
            summary: None,
            workspace: None,
            global: Some(GlobalStoreStatus {
                storage: GlobalStorageStatus {
                    catalog_chunk_count: 0,
                    catalog_chunk_bytes: Observation::observed(0, ObservationSource::CatalogIndex),
                    disk_chunk_count: Observation::skipped(
                        "store is absent; no chunk directory exists on disk",
                    ),
                    disk_chunk_bytes: Observation::skipped(
                        "store is absent; no chunk directory exists on disk",
                    ),
                    unreferenced_blob_count: None,
                    unreferenced_blob_bytes: None,
                    tier1_protected_bytes: 0,
                    tier2_protected_bytes: 0,
                    tier3_evictable_bytes: 0,
                },
                pins: Vec::new(),
                workspaces: Vec::new(),
                cache: Vec::new(),
                journals: Vec::new(),
                incidence_matrix: IncidenceMatrix {
                    columns: Vec::new(),
                    rows: Vec::new(),
                    total_chunk_bytes: 0,
                },
            }),
        },
        (StatusScope::Global, StoreOpenState::Ready(ro)) => {
            let focus_root = workspace_loc
                .as_ref()
                .and_then(|loc| loc.lockfile_path.clone())
                .map(|lockfile_path| RootId::Workspace { lockfile_path });
            let global = build_global_status(
                paths,
                &ro.catalog,
                cfg.cache_budget_bytes,
                opts.reconcile_disk,
                focus_root.as_ref(),
                opts.max_columns,
                warnings,
            )?;
            StatusReport {
                scope: StatusScope::Global,
                store: store_summary,
                summary: None,
                workspace: None,
                global: Some(global),
            }
        }
        _ => unreachable!("non-Ready/non-Absent states already returned Err"),
    };

    Ok(InspectionOutcome {
        data: report,
        warnings: warnings.snapshot_sorted(),
    })
}

fn build_workspace_status(
    loc: &WorkspaceLocation,
    cat: Option<&Catalog>,
) -> Result<WorkspaceStatus> {
    let (manifest_opt, manifest_status, manifest_error) = match &loc.manifest_path {
        None => (None, ObservationStatus::Skipped, None),
        Some(mp) => match LoomManifest::load(mp, false) {
            Ok(m) => (Some(m), ObservationStatus::Observed, None),
            Err(e) => (None, ObservationStatus::Unreadable, Some(e.to_string())),
        },
    };

    let (lockfile_opt, lockfile_status, lockfile_error) = match &loc.lockfile_path {
        None => (None, ObservationStatus::Skipped, None),
        Some(lp) => match fs::read_to_string(lp) {
            Err(e) => (None, ObservationStatus::Unreadable, Some(e.to_string())),
            Ok(text) => match toml::from_str::<LoomLock>(&text) {
                Ok(lf) if lf.schema == RECIPE_SCHEMA_V1 => {
                    (Some(lf), ObservationStatus::Observed, None)
                }
                Ok(lf) => (
                    None,
                    ObservationStatus::Unreadable,
                    Some(format!("unsupported lockfile schema version {}", lf.schema)),
                ),
                Err(e) => (None, ObservationStatus::Unreadable, Some(e.to_string())),
            },
        },
    };

    let mut names: BTreeSet<String> = BTreeSet::new();
    if let Some(m) = &manifest_opt {
        names.extend(m.artifacts.keys().cloned());
    }
    if let Some(lf) = &lockfile_opt {
        for a in &lf.artifacts {
            names.insert(a.name.clone());
        }
    }

    let lockfile_path_str = loc
        .lockfile_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());

    let mut artifacts = Vec::with_capacity(names.len());
    let mut cached_snapshot_ids: Vec<String> = Vec::new();
    let mut workspace_logical_bytes: u64 = 0;

    for name in names {
        let recipe = manifest_opt.as_ref().and_then(|m| m.artifacts.get(&name));
        let locked = lockfile_opt.as_ref().and_then(|lf| lf.find(&name));

        let locked_tree_digest = locked.map(|l| l.output.tree_digest.clone());
        let recipe_drifted = match (recipe, locked) {
            (Some(r), Some(l)) => Some(l.recipe_digest != r.recipe_digest),
            _ => None,
        };

        let (cached, registered_in_store, logical_bytes, distinct_chunk_bytes, usage) =
            match (cat, locked) {
                (None, Some(_)) => (
                    Observation::observed(false, ObservationSource::CatalogIndex),
                    Observation::observed(false, ObservationSource::CatalogIndex),
                    None,
                    None,
                    UsageFreshness::NeverRecorded,
                ),
                (None, None) | (Some(_), None) => (
                    Observation::skipped("artifact is not locked in `loom.lock`"),
                    Observation::skipped("artifact is not locked in `loom.lock`"),
                    None,
                    None,
                    UsageFreshness::NeverRecorded,
                ),
                (Some(cat), Some(l)) => match TreeDigest::parse_canonical(&l.output.tree_digest) {
                    Err(e) => (
                        Observation::unreadable(format!("invalid locked tree_digest: {e}")),
                        Observation::unreadable(format!("invalid locked tree_digest: {e}")),
                        None,
                        None,
                        UsageFreshness::NeverRecorded,
                    ),
                    Ok(td) => {
                        let registered_snap = match &lockfile_path_str {
                            Some(lp) => find_registered_lockfile_snapshot(cat, lp, &name, td)?,
                            None => None,
                        };
                        let registered = registered_snap.is_some();
                        let snap_opt = match registered_snap {
                            Some(pair) => Some(pair),
                            None => find_catalog_snapshot_by_tree_digest(cat, td)?,
                        };
                        match snap_opt {
                            Some((sid, logical)) => {
                                let distinct = snapshot_distinct_chunk_bytes(cat, &sid)?;
                                let usage = find_snapshot_usage(cat, &sid)?;
                                cached_snapshot_ids.push(sid);
                                workspace_logical_bytes =
                                    workspace_logical_bytes.saturating_add(logical);
                                (
                                    Observation::observed(true, ObservationSource::CatalogIndex),
                                    Observation::observed(
                                        registered,
                                        ObservationSource::CatalogIndex,
                                    ),
                                    Some(logical),
                                    Some(distinct),
                                    usage,
                                )
                            }
                            None => (
                                Observation::observed(false, ObservationSource::CatalogIndex),
                                Observation::observed(registered, ObservationSource::CatalogIndex),
                                None,
                                None,
                                UsageFreshness::NeverRecorded,
                            ),
                        }
                    }
                },
            };

        let drift_state = match (manifest_status, recipe, locked) {
            (ObservationStatus::Skipped | ObservationStatus::Unreadable, None, Some(_)) => {
                ArtifactDriftState::LockfileOnly
            }
            (_, Some(_), None) => ArtifactDriftState::Unlocked,
            (_, None, Some(_)) => ArtifactDriftState::StaleInLockfile,
            (_, Some(_), Some(_)) if recipe_drifted == Some(true) => {
                ArtifactDriftState::LockfileDrifted
            }
            (_, Some(_), Some(_)) => match (cached.value, registered_in_store.value) {
                (Some(true), Some(true)) => ArtifactDriftState::Synced,
                (Some(true), _) => ArtifactDriftState::Unregistered,
                _ => ArtifactDriftState::NotCached,
            },
            (_, None, None) => ArtifactDriftState::Unlocked,
        };

        artifacts.push(WorkspaceArtifactStatus {
            name,
            drift_state,
            declared_in_manifest: recipe.is_some(),
            locked_tree_digest,
            recipe_drifted,
            registered_in_store,
            cached,
            logical_bytes,
            distinct_chunk_bytes,
            usage,
        });
    }

    let storage = match cat {
        Some(cat) => compute_workspace_storage_accounting(
            cat,
            lockfile_path_str.as_deref(),
            &cached_snapshot_ids,
            workspace_logical_bytes,
        )?,
        None => WorkspaceStorageAccounting::default(),
    };

    Ok(WorkspaceStatus {
        root_dir: loc.root_dir.to_string_lossy().into_owned(),
        manifest_path: loc
            .manifest_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        lockfile_path: lockfile_path_str,
        manifest_status,
        manifest_error,
        lockfile_status,
        lockfile_error,
        artifacts,
        storage,
    })
}

fn find_snapshot_usage(cat: &Catalog, snapshot_id: &str) -> Result<UsageFreshness> {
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

fn find_catalog_snapshot_by_tree_digest(
    cat: &Catalog,
    td: TreeDigest,
) -> Result<Option<(String, u64)>> {
    cat.conn()
        .query_row(
            "SELECT snapshot_id, logical_bytes FROM snapshots WHERE root_tree_digest = ?1 ORDER BY created_at DESC LIMIT 1",
            params![td.as_bytes().as_slice()],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64)),
        )
        .optional()
        .map_err(|e| LoomError::Catalog(e.to_string()))
}

fn find_registered_lockfile_snapshot(
    cat: &Catalog,
    lockfile_path: &str,
    artifact_name: &str,
    td: TreeDigest,
) -> Result<Option<(String, u64)>> {
    cat.conn()
        .query_row(
            "SELECT s.snapshot_id, s.logical_bytes
             FROM lockfile_roots lr
             JOIN snapshots s ON s.snapshot_id = lr.snapshot_id
             WHERE lr.lockfile_path = ?1 AND lr.artifact_name = ?2 AND lr.tree_digest = ?3
             LIMIT 1",
            params![lockfile_path, artifact_name, td.as_bytes().as_slice()],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64)),
        )
        .optional()
        .map_err(|e| LoomError::Catalog(e.to_string()))
}

fn snapshot_distinct_chunk_bytes(cat: &Catalog, snapshot_id: &str) -> Result<u64> {
    let bytes: i64 = cat
        .conn()
        .query_row(
            "SELECT COALESCE(SUM(length), 0) FROM (
                SELECT DISTINCT mc.chunk_digest, mc.length
                FROM snapshot_maps sm
                JOIN map_chunks mc ON mc.map_kind = sm.map_kind AND mc.map_digest = sm.map_digest
                WHERE sm.snapshot_id = ?1
            )",
            params![snapshot_id],
            |r| r.get(0),
        )
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
    Ok(bytes as u64)
}

fn load_catalog_chunk_totals(cat: &Catalog) -> Result<(usize, u64)> {
    let mut stmt = cat
        .conn()
        .prepare("SELECT DISTINCT chunk_digest, length FROM map_chunks")
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
    let mut count = 0usize;
    let mut bytes = 0u64;
    for r in stmt
        .query_map([], |r| r.get::<_, i64>(1))
        .map_err(|e| LoomError::Catalog(e.to_string()))?
    {
        count += 1;
        bytes = bytes.saturating_add(r.map_err(|e| LoomError::Catalog(e.to_string()))? as u64);
    }
    Ok((count, bytes))
}

fn scan_disk_chunks(paths: &StorePaths) -> Result<(usize, u64)> {
    let blob_store = LooseBlobStore::open_readonly(paths.chunks_dir.clone(), paths.tmp_dir.clone());
    let all = blob_store.list_all()?;
    let mut bytes = 0u64;
    for cd in &all {
        let hex = cd.to_hex();
        let p = paths.chunks_dir.join(&hex[..2]).join(&hex);
        if let Ok(m) = fs::metadata(&p) {
            bytes = bytes.saturating_add(m.len());
        }
    }
    Ok((all.len(), bytes))
}

/// Tier-A/B aggregate summary that NEVER reads external `loom.lock` files or leaks
/// unrelated paths/pin names (strict human / `--json` visibility parity).
fn build_aggregate_summary(
    paths: &StorePaths,
    cat: &Catalog,
    reconcile_disk: bool,
) -> Result<AggregateStoreSummary> {
    let (catalog_chunk_count, catalog_chunk_bytes_val) = load_catalog_chunk_totals(cat)?;
    let disk_chunk_bytes = if reconcile_disk {
        let (_, b) = scan_disk_chunks(paths)?;
        Observation::observed(b, ObservationSource::DiskWalk)
    } else {
        Observation::skipped(
            "disk chunk walk not requested; run `loom verify`, `loom gc --dry-run`, or `loom status --all --reconcile-disk` to reconcile on-disk blobs",
        )
    };

    let pin_count: usize = cat
        .conn()
        .query_row("SELECT COUNT(*) FROM pins", [], |r| r.get::<_, i64>(0))
        .map_err(|e| LoomError::Catalog(e.to_string()))? as usize;
    let workspace_count: usize = cat
        .conn()
        .query_row(
            "SELECT COUNT(DISTINCT lockfile_path) FROM lockfile_roots",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map_err(|e| LoomError::Catalog(e.to_string()))? as usize;
    let tier3_snapshot_count: usize = cat
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM snapshots s
             WHERE NOT EXISTS (SELECT 1 FROM pins p WHERE p.snapshot_id = s.snapshot_id)
               AND NOT EXISTS (SELECT 1 FROM lockfile_roots lr WHERE lr.snapshot_id = s.snapshot_id)",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map_err(|e| LoomError::Catalog(e.to_string()))? as usize;

    let mut journal_snap_ids: HashSet<String> = HashSet::new();
    let mut unreadable_journal_count = 0usize;
    for jp in list_journal_files(&paths.journal_dir)? {
        match read_journal_file(&jp) {
            Ok(j) => {
                journal_snap_ids.insert(j.snapshot_id);
            }
            Err(_) => {
                unreadable_journal_count += 1;
            }
        }
    }

    let snap_chunks = load_all_snapshot_chunks(cat)?;
    let mut tier1_snaps: HashSet<String> = HashSet::new();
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
    tier1_snaps.extend(journal_snap_ids);

    let mut tier2_snaps: HashSet<String> = HashSet::new();
    {
        let mut stmt = cat
            .conn()
            .prepare("SELECT DISTINCT snapshot_id FROM lockfile_roots")
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        for r in stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| LoomError::Catalog(e.to_string()))?
        {
            tier2_snaps.insert(r.map_err(|e| LoomError::Catalog(e.to_string()))?);
        }
    }

    let (t1_bytes, t2_bytes, t3_bytes) =
        compute_tier_disjoint_bytes(&snap_chunks, &tier1_snaps, &tier2_snaps);

    Ok(AggregateStoreSummary {
        catalog_chunk_count,
        catalog_chunk_bytes: Observation::observed(
            catalog_chunk_bytes_val,
            ObservationSource::CatalogIndex,
        ),
        disk_chunk_bytes,
        tier1_protected_bytes: t1_bytes,
        tier2_protected_bytes: t2_bytes,
        tier3_evictable_bytes: t3_bytes,
        pin_count,
        workspace_count,
        tier3_snapshot_count,
        unreadable_journal_count,
    })
}

fn load_all_snapshot_chunks(cat: &Catalog) -> Result<HashMap<String, HashMap<ChunkDigest, u64>>> {
    let mut map: HashMap<String, HashMap<ChunkDigest, u64>> = HashMap::new();
    let mut stmt = cat
        .conn()
        .prepare(
            "SELECT sm.snapshot_id, mc.chunk_digest, mc.length
             FROM snapshot_maps sm
             JOIN map_chunks mc ON mc.map_kind = sm.map_kind AND mc.map_digest = sm.map_digest",
        )
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
    for r in stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Vec<u8>>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| LoomError::Catalog(e.to_string()))?
    {
        let (sid, dv, len) = r.map_err(|e| LoomError::Catalog(e.to_string()))?;
        let arr: [u8; 32] = dv
            .try_into()
            .map_err(|_| LoomError::Catalog("corrupt chunk_digest in map_chunks".to_owned()))?;
        map.entry(sid).or_default().insert(ChunkDigest(arr), len as u64);
    }
    Ok(map)
}

fn compute_tier_disjoint_bytes(
    snap_chunks: &HashMap<String, HashMap<ChunkDigest, u64>>,
    tier1_snaps: &HashSet<String>,
    tier2_snaps: &HashSet<String>,
) -> (u64, u64, u64) {
    let mut t1: HashMap<ChunkDigest, u64> = HashMap::new();
    for sid in tier1_snaps {
        if let Some(c) = snap_chunks.get(sid) {
            t1.extend(c.iter().map(|(&k, &v)| (k, v)));
        }
    }
    let mut t2: HashMap<ChunkDigest, u64> = HashMap::new();
    for sid in tier2_snaps {
        if let Some(c) = snap_chunks.get(sid) {
            for (&cd, &len) in c {
                if !t1.contains_key(&cd) {
                    t2.insert(cd, len);
                }
            }
        }
    }
    let mut t3: HashMap<ChunkDigest, u64> = HashMap::new();
    for (sid, c) in snap_chunks {
        if !tier1_snaps.contains(sid) && !tier2_snaps.contains(sid) {
            for (&cd, &len) in c {
                if !t1.contains_key(&cd) && !t2.contains_key(&cd) {
                    t3.insert(cd, len);
                }
            }
        }
    }
    (
        t1.values().copied().sum(),
        t2.values().copied().sum(),
        t3.values().copied().sum(),
    )
}

/// Tier-B (or Tier-C with `reconcile_disk = true`) global store status powered by
/// `RetentionAnalysis` (RFC 0005 §3 & §7 + RFC 0006 §2 & §4).
fn build_global_status(
    paths: &StorePaths,
    cat: &Catalog,
    cache_budget_bytes: u64,
    reconcile_disk: bool,
    focus: Option<&RootId>,
    max_columns: usize,
    warnings: &WarningCollector,
) -> Result<GlobalStoreStatus> {
    let analysis = RetentionAnalysis::load_from_catalog(
        paths,
        cat,
        cache_budget_bytes,
        AnalysisOptions {
            scan_unreferenced_blobs: reconcile_disk,
        },
        warnings,
    )?;

    let (disk_chunk_count, disk_chunk_bytes) = if reconcile_disk {
        let (cnt, bytes) = scan_disk_chunks(paths)?;
        (
            Observation::observed(cnt, ObservationSource::DiskWalk),
            Observation::observed(bytes, ObservationSource::DiskWalk),
        )
    } else {
        let reason = "disk chunk walk not requested; run `loom verify` or `loom gc --dry-run` to reconcile on-disk blobs";
        (Observation::skipped(reason), Observation::skipped(reason))
    };

    let mut journals = Vec::new();
    for jp in list_journal_files(&paths.journal_dir)? {
        match read_journal_file(&jp) {
            Ok(j) => journals.push(GlobalJournalEntry {
                path: jp.to_string_lossy().into_owned(),
                op_uuid: Some(j.op_uuid),
                observation: StatusObservation {
                    status: ObservationStatus::Observed,
                    reason: None,
                },
            }),
            Err(e) => journals.push(GlobalJournalEntry {
                path: jp.to_string_lossy().into_owned(),
                op_uuid: jp
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::to_owned),
                observation: StatusObservation {
                    status: ObservationStatus::Unreadable,
                    reason: Some(e.to_string()),
                },
            }),
        }
    }

    let mut pins: Vec<GlobalPinEntry> = analysis
        .pins
        .iter()
        .map(|p| GlobalPinEntry {
            name: p.name.clone(),
            snapshot_id: p.snapshot_id.clone(),
            state: p.state.clone(),
            pinned_at: p.pinned_at,
            reason: p.reason.clone(),
            usage: p.usage,
            logical_bytes: p.partition.logical_bytes,
            unique_reclaimable_bytes: p.partition.exclusive_bytes,
            partition: p.partition,
        })
        .collect();
    for j in &analysis.journals {
        pins.push(GlobalPinEntry {
            name: Some(format!("<journal:{}>", j.op_uuid)),
            snapshot_id: j.snapshot_id.clone(),
            state: "in_flight".to_owned(),
            pinned_at: 0,
            reason: None,
            usage: UsageFreshness::NeverRecorded,
            logical_bytes: j.partition.logical_bytes,
            unique_reclaimable_bytes: j.partition.exclusive_bytes,
            partition: j.partition,
        });
    }

    let workspaces: Vec<GlobalWorkspaceEntry> = analysis
        .workspaces
        .iter()
        .map(|w| GlobalWorkspaceEntry {
            lockfile_path: w.lockfile_path.clone(),
            observation: match &w.unreadable_reason {
                Some(reason) => StatusObservation {
                    status: ObservationStatus::Unreadable,
                    reason: Some(reason.clone()),
                },
                None => StatusObservation {
                    status: ObservationStatus::Observed,
                    reason: None,
                },
            },
            retention: w.retention,
            artifact_count: if w.retention == "stale" {
                w.stale_artifact_count
            } else {
                w.live_artifact_count
            },
            stale_artifact_count: w.stale_artifact_count,
            usage: w.usage,
            logical_bytes: w.partition.logical_bytes,
            unique_reclaimable_bytes: w.partition.exclusive_bytes,
            partition: w.partition,
        })
        .collect();

    let cache: Vec<GlobalCacheEntry> = analysis
        .cache
        .iter()
        .map(|c| GlobalCacheEntry {
            snapshot_id: c.snapshot_id.clone(),
            origin: c.origin.clone(),
            band: match c.band {
                CacheBand::BandA => "band_a",
                CacheBand::BandB => "band_b",
            },
            usage: c.usage,
            logical_bytes: c.partition.logical_bytes,
            unique_reclaimable_bytes: c.partition.exclusive_bytes,
            partition: c.partition,
        })
        .collect();

    let incidence_matrix = analysis.incidence_matrix(focus, max_columns);

    Ok(GlobalStoreStatus {
        storage: GlobalStorageStatus {
            catalog_chunk_count: analysis.catalog_chunk_count,
            catalog_chunk_bytes: Observation::observed(
                analysis.catalog_chunk_bytes,
                ObservationSource::CatalogIndex,
            ),
            disk_chunk_count,
            disk_chunk_bytes,
            unreferenced_blob_count: analysis.unreferenced_blob_count,
            unreferenced_blob_bytes: analysis.unreferenced_blob_bytes,
            tier1_protected_bytes: analysis.tier1_protected_bytes,
            tier2_protected_bytes: analysis.tier2_protected_bytes,
            tier3_evictable_bytes: analysis.tier3_evictable_bytes,
        },
        pins,
        workspaces,
        cache,
        journals,
        incidence_matrix,
    })
}

// ============================================================================
// `loom verify` (RFC 0005 §1, §3, §6)
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct VerifyInspectionReport {
    pub store: StoreSummary,
    pub objects_checked: usize,
    pub chunks_checked: usize,
    pub meta_files_checked: usize,
    pub tree_edges_checked: usize,
    pub map_chunks_checked: usize,
}

pub fn inspect_verify(
    paths: &StorePaths,
    warnings: &WarningCollector,
) -> Result<InspectionOutcome<VerifyInspectionReport>> {
    let cfg = LoomConfig::load_for_store(&paths.root)?;
    let open_state = open_store_readonly(paths)?;
    let store_summary = StoreSummary::from_open_state(paths, &open_state, cfg.cache_budget_bytes);

    let ro = match open_state {
        StoreOpenState::Absent => {
            return Err(LoomError::NotFound(format!(
                "no Loom store found at `{}`",
                paths.root.display()
            )));
        }
        StoreOpenState::Ready(ro) => ro,
        other => return Err(other.into_error(paths).unwrap()),
    };

    let r: VerifyReport = verify_catalog_locked(paths, &ro.catalog)?;
    Ok(InspectionOutcome {
        data: VerifyInspectionReport {
            store: store_summary,
            objects_checked: r.objects_checked,
            chunks_checked: r.chunks_checked,
            meta_files_checked: r.meta_files_checked,
            tree_edges_checked: r.tree_edges_checked,
            map_chunks_checked: r.map_chunks_checked,
        },
        warnings: warnings.snapshot_sorted(),
    })
}

// ============================================================================
// `loom gc` (both `--dry-run` and apply, RFC 0005 §3 & §5)
// ============================================================================

/// Distinguishes catalog-referenced chunks removed due to snapshot eviction from
/// unreferenced orphan chunk blobs discovered on disk (RFC 0005 §3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiskReconciliation {
    pub catalog_chunks_removed: usize,
    pub catalog_bytes_freed: u64,
    pub orphan_chunks_removed: usize,
    pub orphan_bytes_freed: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct GcInspectionReport {
    pub dry_run: bool,
    pub store: StoreSummary,
    pub disk_reconciliation: Observation<DiskReconciliation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub what_if_preview: Option<CleanupPreview>,
    pub blocked_by_unreadable_journals: Vec<UnreadableJournalSummary>,
    pub tier1_roots: usize,
    pub tier2_live_lockfiles: usize,
    pub stale_lockfile_rows_pruned: usize,
    pub tier3_band_a_evicted: usize,
    pub tier3_band_b_evicted: usize,
    pub tier3_retained: usize,
    pub evictable_bytes_before: u64,
    pub evictable_bytes_after: u64,
    pub budget_bytes: u64,
    pub snapshots_removed: usize,
    pub objects_removed: usize,
    pub chunks_removed: usize,
    pub stale_meta_removed: usize,
    pub tmp_files_removed: usize,
    pub bytes_freed: u64,
}

fn run_with_collector<T>(
    warnings: &WarningCollector,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let collected = std::sync::Arc::new(std::sync::Mutex::new(Vec::<LoomWarning>::new()));
    let sink_buf = collected.clone();
    let res = crate::diag::with_warning_sink(
        std::sync::Arc::new(move |w: &LoomWarning| {
            sink_buf
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(w.clone());
        }),
        f,
    );
    warnings.extend(
        collected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..),
    );
    res
}

pub fn inspect_gc(
    paths: &StorePaths,
    opts: GcOptions,
    warnings: &WarningCollector,
) -> Result<(InspectionOutcome<GcInspectionReport>, Option<LoomError>)> {
    inspect_gc_with_what_if(paths, opts, &[], warnings)
}

pub fn inspect_gc_with_what_if(
    paths: &StorePaths,
    opts: GcOptions,
    what_if_drop: &[String],
    warnings: &WarningCollector,
) -> Result<(InspectionOutcome<GcInspectionReport>, Option<LoomError>)> {
    if !what_if_drop.is_empty() && !opts.dry_run {
        return Err(LoomError::SyncPrecondition {
            path: paths.root.clone(),
            reason: "`--what-if-drop` is strictly read-only and requires `--dry-run`".to_owned(),
            help: Some("Pass `--dry-run` together with `--what-if-drop <root>`.".to_owned()),
        });
    }

    let cfg = LoomConfig::load_for_store(&paths.root)?;
    let open_state = open_store_readonly(paths)?;
    let store_summary = StoreSummary::from_open_state(paths, &open_state, cfg.cache_budget_bytes);

    if let Some(err) = open_state.into_error(paths) {
        return Err(err);
    }

    if matches!(open_state, StoreOpenState::Absent) {
        if !what_if_drop.is_empty() {
            return Err(LoomError::NotFound(format!(
                "retention root `{}` (store is absent)",
                what_if_drop[0]
            )));
        }
        let budget = if opts.prune_cache {
            0
        } else {
            opts.cache_budget_override.unwrap_or(cfg.cache_budget_bytes)
        };
        return Ok((
            InspectionOutcome {
                data: GcInspectionReport {
                    dry_run: opts.dry_run,
                    store: store_summary,
                    disk_reconciliation: Observation::skipped(
                        "store is absent; no chunk directory exists on disk",
                    ),
                    what_if_preview: None,
                    blocked_by_unreadable_journals: Vec::new(),
                    tier1_roots: 0,
                    tier2_live_lockfiles: 0,
                    stale_lockfile_rows_pruned: 0,
                    tier3_band_a_evicted: 0,
                    tier3_band_b_evicted: 0,
                    tier3_retained: 0,
                    evictable_bytes_before: 0,
                    evictable_bytes_after: 0,
                    budget_bytes: budget,
                    snapshots_removed: 0,
                    objects_removed: 0,
                    chunks_removed: 0,
                    stale_meta_removed: 0,
                    tmp_files_removed: 0,
                    bytes_freed: 0,
                },
                warnings: warnings.snapshot_sorted(),
            },
            None,
        ));
    }

    let (report, what_if_preview): (ExtendedGcReport, Option<CleanupPreview>) = if opts.dry_run {
        // Hold ONE ReadOnlyStore / LOCK_SH across both `what_if_preview` and dry-run GC
        // so both observe the exact same store snapshot with zero TOCTOU!
        let StoreOpenState::Ready(mut ro) = open_state else {
            unreachable!();
        };
        let what_if = if !what_if_drop.is_empty() {
            let analysis = RetentionAnalysis::load_from_catalog(
                paths,
                &ro.catalog,
                cfg.cache_budget_bytes,
                AnalysisOptions {
                    scan_unreferenced_blobs: false,
                },
                warnings,
            )?;
            let mut selected = Vec::new();
            for spec in what_if_drop {
                selected.extend(analysis.resolve_drop_spec(spec)?);
            }
            Some(analysis.preview_drop(&selected, opts.prune_cache))
        } else {
            None
        };
        let blob_store =
            LooseBlobStore::open_readonly(paths.chunks_dir.clone(), paths.tmp_dir.clone());
        let gc_rep = run_with_collector(warnings, || {
            run_three_tier_gc_locked(paths, &mut ro.catalog, &blob_store, &opts)
        })?;
        (gc_rep, what_if)
    } else {
        drop(open_state);
        let gc_rep = run_with_collector(warnings, || gc_three_tier(paths, opts.clone()))?;
        (gc_rep, None)
    };

    let blocked_by_unreadable_journals: Vec<UnreadableJournalSummary> = report
        .unreadable_journals
        .iter()
        .map(summarize_unreadable_journal)
        .collect();
    let blocking_err = if !blocked_by_unreadable_journals.is_empty() {
        Some(LoomError::SyncPrecondition {
            path: paths.journal_dir.clone(),
            reason: format!(
                "{} unreadable sync journal(s) block `loom gc` from deleting chunks",
                blocked_by_unreadable_journals.len()
            ),
            help: Some(
                "Run `loom recover --dry-run` to inspect damaged journals and resolve them before running `loom gc`."
                    .to_owned(),
            ),
        })
    } else {
        None
    };

    Ok((
        InspectionOutcome {
            data: GcInspectionReport {
                dry_run: opts.dry_run,
                store: store_summary,
                disk_reconciliation: Observation::observed(
                    DiskReconciliation {
                        catalog_chunks_removed: report.catalog_chunks_removed,
                        catalog_bytes_freed: report.catalog_bytes_freed,
                        orphan_chunks_removed: report.orphan_chunks_removed,
                        orphan_bytes_freed: report.orphan_bytes_freed,
                    },
                    ObservationSource::DiskWalk,
                ),
                what_if_preview,
                blocked_by_unreadable_journals,
                tier1_roots: report.tier1_roots,
                tier2_live_lockfiles: report.tier2_live_lockfiles,
                stale_lockfile_rows_pruned: report.stale_lockfile_rows_pruned,
                tier3_band_a_evicted: report.tier3_band_a_evicted,
                tier3_band_b_evicted: report.tier3_band_b_evicted,
                tier3_retained: report.tier3_retained,
                evictable_bytes_before: report.evictable_bytes_before,
                evictable_bytes_after: report.evictable_bytes_after,
                budget_bytes: report.budget_bytes,
                snapshots_removed: report.base.snapshots_removed,
                objects_removed: report.base.objects_removed,
                chunks_removed: report.base.chunks_removed,
                stale_meta_removed: report.base.stale_meta_removed,
                tmp_files_removed: report.base.tmp_files_removed,
                bytes_freed: report.base.bytes_freed,
            },
            warnings: warnings.snapshot_sorted(),
        },
        blocking_err,
    ))
}

// ============================================================================
// `loom recover` (both `--dry-run` and apply/ack-manual, RFC 0005 §1, §3, §5)
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct RecoveryJournalEntry {
    pub op_uuid: String,
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecoverReport {
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ack_manual: Option<String>,
    pub store: StoreSummary,
    pub journals: Vec<RecoveryJournalEntry>,
}

/// Inspect or apply sync recovery. On State 4 (ambiguous) journals, returns `Ok`
/// paired with `Some(LoomError::AmbiguousRecovery)` so `--json` emits both `data.journals`
/// and `error` while exiting with code `3` (RFC 0005 §5).
pub fn inspect_recover(
    paths: &StorePaths,
    dry_run: bool,
    ack_manual: Option<&str>,
    warnings: &WarningCollector,
) -> Result<(InspectionOutcome<RecoverReport>, Option<LoomError>)> {
    let cfg = LoomConfig::load_for_store(&paths.root)?;
    let open_state = open_store_readonly(paths)?;
    let store_summary = StoreSummary::from_open_state(paths, &open_state, cfg.cache_budget_bytes);

    if let Some(op_uuid) = ack_manual {
        if let Some(err) = open_state.into_error(paths) {
            return Err(err);
        }
        if matches!(open_state, StoreOpenState::Absent) {
            return Err(LoomError::NotFound(format!("journal `{op_uuid}`")));
        }
        drop(open_state);
        run_with_collector(warnings, || ack_manual_recovery(paths, op_uuid))?;
        return Ok((
            InspectionOutcome {
                data: RecoverReport {
                    dry_run: false,
                    ack_manual: Some(op_uuid.to_owned()),
                    store: store_summary,
                    journals: Vec::new(),
                },
                warnings: warnings.snapshot_sorted(),
            },
            None,
        ));
    }

    match &open_state {
        StoreOpenState::NewerSchemaVersion { .. }
        | StoreOpenState::ReadOnlyUncheckpointedWal { .. } => {
            return Err(open_state.into_error(paths).unwrap());
        }
        StoreOpenState::Absent => {
            return Ok((
                InspectionOutcome {
                    data: RecoverReport {
                        dry_run,
                        ack_manual: None,
                        store: store_summary,
                        journals: Vec::new(),
                    },
                    warnings: warnings.snapshot_sorted(),
                },
                None,
            ));
        }
        StoreOpenState::IncompleteMissingCatalog { .. } | StoreOpenState::UninitializedSchema
            if dry_run =>
        {
            // RFC 0005 §1: `recover --dry-run` STILL inspects `journal/*.loom-journal` on disk
            // even when `catalog.sqlite` is missing or uninitialized!
            let reason = match &open_state {
                StoreOpenState::IncompleteMissingCatalog { .. } => {
                    "missing `catalog.sqlite`".to_owned()
                }
                StoreOpenState::UninitializedSchema => {
                    "schema version 0 (uninitialized)".to_owned()
                }
                _ => unreachable!(),
            };
            warnings.push(LoomWarning::IncompleteCatalog {
                path: paths.catalog_path.clone(),
                reason,
            });
        }
        StoreOpenState::IncompleteMissingCatalog { .. } | StoreOpenState::UninitializedSchema => {
            return Err(open_state.into_error(paths).unwrap());
        }
        _ => {}
    }
    drop(open_state);

    let actions = run_with_collector(warnings, || recover_command(paths, dry_run))?;
    let mut journals = Vec::with_capacity(actions.len());
    let mut first_ambiguous: Option<LoomError> = None;

    for action in actions {
        match action {
            RecoveryAction::AbortedOriginalIntact { op_uuid, target } => {
                journals.push(RecoveryJournalEntry {
                    op_uuid,
                    state: "original_intact",
                    target_path: Some(target.to_string_lossy().into_owned()),
                    snapshot_id: None,
                    summary: if dry_run {
                        "original intact (would clean stage and journal)".to_owned()
                    } else {
                        "original intact (cleaned stage and journal)".to_owned()
                    },
                    help: None,
                });
            }
            RecoveryAction::RestoredBackup { op_uuid, target } => {
                journals.push(RecoveryJournalEntry {
                    op_uuid,
                    state: "restore_backup",
                    target_path: Some(target.to_string_lossy().into_owned()),
                    snapshot_id: None,
                    summary: if dry_run {
                        "would restore backup to target path".to_owned()
                    } else {
                        "restored backup to target path".to_owned()
                    },
                    help: None,
                });
            }
            RecoveryAction::FinalizedInstalledStage {
                op_uuid,
                target,
                snapshot_id,
            } => {
                journals.push(RecoveryJournalEntry {
                    op_uuid,
                    state: "finalize_stage",
                    target_path: Some(target.to_string_lossy().into_owned()),
                    snapshot_id: Some(snapshot_id),
                    summary: if dry_run {
                        "would finalize installed stage and clean backup".to_owned()
                    } else {
                        "finalized installed stage and cleaned backup".to_owned()
                    },
                    help: None,
                });
            }
            RecoveryAction::ResumedBackupCleanup { op_uuid, target } => {
                journals.push(RecoveryJournalEntry {
                    op_uuid,
                    state: "resume_backup_cleanup",
                    target_path: Some(target.to_string_lossy().into_owned()),
                    snapshot_id: None,
                    summary: if dry_run {
                        "would finish removing backup directory".to_owned()
                    } else {
                        "completed removing backup directory".to_owned()
                    },
                    help: None,
                });
            }
            RecoveryAction::Ambiguous {
                op_uuid,
                summary,
                help,
            } => {
                // Attempt to enrich target_path / snapshot_id from the journal file if readable.
                let (target_path, snapshot_id) = paths
                    .journal_dir
                    .join(format!("{op_uuid}.loom-journal"))
                    .pipe_if_exists(|p| {
                        read_journal_file(p).ok().map(|j| {
                            (
                                Some(j.target_path.to_string_lossy().into_owned()),
                                Some(j.snapshot_id),
                            )
                        })
                    })
                    .unwrap_or((None, None));
                if first_ambiguous.is_none() {
                    first_ambiguous = Some(LoomError::AmbiguousRecovery {
                        op_uuid: op_uuid.clone(),
                        summary: summary.clone(),
                        help: help.clone(),
                    });
                }
                journals.push(RecoveryJournalEntry {
                    op_uuid,
                    state: "ambiguous",
                    target_path,
                    snapshot_id,
                    summary,
                    help: Some(help),
                });
            }
        }
    }

    Ok((
        InspectionOutcome {
            data: RecoverReport {
                dry_run,
                ack_manual: None,
                store: store_summary,
                journals,
            },
            warnings: warnings.snapshot_sorted(),
        },
        first_ambiguous,
    ))
}

trait PathExt {
    fn pipe_if_exists<T>(&self, f: impl FnOnce(&Path) -> Option<T>) -> Option<T>;
}

impl PathExt for PathBuf {
    fn pipe_if_exists<T>(&self, f: impl FnOnce(&Path) -> Option<T>) -> Option<T> {
        if self.exists() { f(self) } else { None }
    }
}

// ============================================================================
// `loom unpin` (both `--dry-run` and apply, RFC 0005 §5 & RFC 0006 preview)
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct UnpinReport {
    pub dry_run: bool,
    pub store: StoreSummary,
    pub target: String,
    pub pins_affected: usize,
    pub snapshot_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub other_active_pins: usize,
    pub distinct_chunk_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk_impact: Option<CleanupPreview>,
}

pub fn inspect_unpin(
    paths: &StorePaths,
    target: &str,
    dry_run: bool,
    warnings: &WarningCollector,
) -> Result<InspectionOutcome<UnpinReport>> {
    let cfg = LoomConfig::load_for_store(&paths.root)?;
    let open_state = open_store_readonly(paths)?;
    let store_summary = StoreSummary::from_open_state(paths, &open_state, cfg.cache_budget_bytes);

    if let Some(err) = open_state.into_error(paths) {
        return Err(err);
    }
    let StoreOpenState::Ready(ro) = open_state else {
        return Err(LoomError::NotFound(format!("pin `{target}`")));
    };

    let target_info = preview_unpin_target(&ro.catalog, target)?;
    let analysis = RetentionAnalysis::load_from_catalog(
        paths,
        &ro.catalog,
        cfg.cache_budget_bytes,
        AnalysisOptions {
            scan_unreferenced_blobs: false,
        },
        warnings,
    )?;
    let distinct_chunk_bytes = target_info
        .selected_roots
        .first()
        .and_then(|rid| analysis.partition_for(rid))
        .map(|p| p.distinct_chunk_bytes)
        .unwrap_or(0);
    let chunk_impact = analysis.preview_drop(&target_info.selected_roots, false);

    if dry_run {
        return Ok(InspectionOutcome {
            data: UnpinReport {
                dry_run: true,
                store: store_summary,
                target: target.to_owned(),
                pins_affected: target_info.pins_affected,
                snapshot_id: Some(target_info.snapshot_id.to_string()),
                reason: target_info.reason,
                other_active_pins: target_info.other_active_pins,
                distinct_chunk_bytes,
                chunk_impact: Some(chunk_impact),
            },
            warnings: warnings.snapshot_sorted(),
        });
    }

    drop(ro);
    let count = run_with_collector(warnings, || unpin_artifact(paths, target))?;
    Ok(InspectionOutcome {
        data: UnpinReport {
            dry_run: false,
            store: store_summary,
            target: target.to_owned(),
            pins_affected: count,
            snapshot_id: Some(target_info.snapshot_id.to_string()),
            reason: target_info.reason,
            other_active_pins: target_info.other_active_pins,
            distinct_chunk_bytes,
            chunk_impact: Some(chunk_impact),
        },
        warnings: warnings.snapshot_sorted(),
    })
}

struct UnpinTargetInfo {
    pins_affected: usize,
    snapshot_id: SnapshotId,
    reason: Option<String>,
    other_active_pins: usize,
    selected_roots: Vec<RootId>,
}

fn preview_unpin_target(cat: &Catalog, target: &str) -> Result<UnpinTargetInfo> {
    if target.starts_with("snap_") {
        let sid = SnapshotId::parse(target)?;
        let existing = cat.list_pins_for_snapshot(&sid)?;
        let active: Vec<_> = existing
            .into_iter()
            .filter(|p| p.state == crate::meta::PinState::Active)
            .collect();
        if active.is_empty() {
            return Err(LoomError::NotFound(format!("active pin for {sid}")));
        }
        let reason = active.iter().find_map(|p| p.reason.clone());
        let selected_roots = active
            .iter()
            .map(|p| RootId::Pin { pin_id: p.pin_id })
            .collect();
        return Ok(UnpinTargetInfo {
            pins_affected: active.len(),
            snapshot_id: sid,
            reason,
            other_active_pins: 0,
            selected_roots,
        });
    }
    let pin = cat
        .get_active_pin_by_name(target)?
        .ok_or_else(|| LoomError::NotFound(format!("pin `{target}`")))?;
    let all = cat.list_pins_for_snapshot(&pin.snapshot_id)?;
    let other_active_pins = all
        .iter()
        .filter(|p| p.state == crate::meta::PinState::Active && p.pin_id != pin.pin_id)
        .count();
    Ok(UnpinTargetInfo {
        pins_affected: 1,
        snapshot_id: pin.snapshot_id,
        reason: pin.reason,
        other_active_pins,
        selected_roots: vec![RootId::Pin { pin_id: pin.pin_id }],
    })
}

/// Helper for mapping `WorkspaceLockState` (used by legacy `store_status` callers).
pub fn workspace_lock_state_label(state: &WorkspaceLockState) -> &'static str {
    match state {
        WorkspaceLockState::Live => "live",
        WorkspaceLockState::Unreadable { .. } => "unreadable",
        WorkspaceLockState::Stale => "stale",
    }
}
