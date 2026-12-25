use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::blob::{BlobStore, LooseBlobStore};
use crate::catalog::{Catalog, StoreOpenState, StorePaths, open_store_readonly, unix_now};
use crate::diag::{LoomWarning, WarningCollector};
use crate::error::{LoomError, Result};
use crate::journal::{list_journal_files, read_journal_file};
use crate::recipe::LoomConfig;
use crate::retention::{
    UnreadableJournalEntry, WorkspaceLockState, verify_lockfile_roots_with_collector,
};
use crate::wire::{ChunkDigest, SnapshotId};

pub const DEFAULT_MAX_INCIDENCE_COLUMNS: usize = 6;

/// Stable identifier for any retention root in $R = R_1 \cup R_2 \cup R_3$ (RFC 0006 §1–§2).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RootId {
    Pin { pin_id: i64 },
    Journal { op_uuid: String },
    Workspace { lockfile_path: PathBuf },
    Cache { snapshot_id: SnapshotId },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheBand {
    BandA,
    BandB,
}

/// Exact five-quantity accounting partition for a root or workspace (RFC 0006 §1).
///
/// Invariant:
/// `shared_with_protected_bytes + shared_with_cache_only_bytes + exclusive_bytes == distinct_chunk_bytes`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ChunkPartition {
    pub logical_bytes: u64,
    pub distinct_chunk_bytes: u64,
    pub shared_with_protected_bytes: u64,
    pub shared_with_cache_only_bytes: u64,
    pub exclusive_bytes: u64,
}

/// Advisory `usage.last_used_at` timestamp (RFC 0006 §5).
/// Never labeled "unused" and never drives auto-expiration of Tier 1/2 roots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UsageFreshness {
    Recorded { last_used_at: i64 },
    NeverRecorded,
}

impl UsageFreshness {
    pub fn format_relative(self, now: i64) -> String {
        match self {
            UsageFreshness::NeverRecorded => "never recorded".to_owned(),
            UsageFreshness::Recorded { last_used_at } => format_age_secs(now.saturating_sub(last_used_at)),
        }
    }
}

pub fn format_age_secs(delta: i64) -> String {
    let s = delta.max(0);
    if s < 60 {
        format!("{s}s ago")
    } else if s < 3600 {
        format!("{}m ago", s / 60)
    } else if s < 86_400 {
        format!("{}h ago", s / 3600)
    } else {
        format!("{}d ago", s / 86_400)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PinRootSummary {
    pub root_id: RootId,
    pub pin_id: i64,
    pub snapshot_id: String,
    pub name: Option<String>,
    pub state: String,
    pub pinned_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub usage: UsageFreshness,
    pub partition: ChunkPartition,
}

#[derive(Debug, Clone, Serialize)]
pub struct JournalRootSummary {
    pub root_id: RootId,
    pub op_uuid: String,
    pub snapshot_id: String,
    pub target_path: String,
    pub partition: ChunkPartition,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceRootSummary {
    pub root_id: RootId,
    pub lockfile_path: String,
    pub retention: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreadable_reason: Option<String>,
    pub live_artifact_count: usize,
    pub stale_artifact_count: usize,
    pub usage: UsageFreshness,
    pub partition: ChunkPartition,
}

#[derive(Debug, Clone, Serialize)]
pub struct CacheRootSummary {
    pub root_id: RootId,
    pub snapshot_id: String,
    pub origin: String,
    pub band: CacheBand,
    pub usage: UsageFreshness,
    pub partition: ChunkPartition,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnreadableJournalSummary {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CleanupPreview {
    pub selected_roots: Vec<RootId>,
    pub prune_cache: bool,
    pub newly_unreachable_bytes: u64,
    pub newly_unreachable_chunks: usize,
    pub newly_demoted_to_cache_bytes: u64,
    pub still_protected_bytes: u64,
    pub blocking_protected_roots: Vec<RootId>,
    pub blocked_by_unreadable_journals: Vec<UnreadableJournalSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IncidenceColumnKind {
    Workspace,
    Pin,
    Journal,
    OtherProtected { count: usize },
    Cache { count: usize },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IncidenceColumn {
    pub id: String,
    pub label: String,
    pub kind: IncidenceColumnKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IncidenceRow {
    pub holders: Vec<bool>,
    pub chunk_count: usize,
    pub chunk_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IncidenceMatrix {
    pub columns: Vec<IncidenceColumn>,
    pub rows: Vec<IncidenceRow>,
    pub total_chunk_bytes: u64,
}

#[derive(Debug, Clone, Default)]
pub struct AnalysisOptions {
    pub scan_unreferenced_blobs: bool,
}

/// Complete, strictly read-only, in-memory set-theoretic retention analysis (RFC 0006 §2).
pub struct RetentionAnalysis {
    pub store_root: PathBuf,
    pub store_initialized: bool,
    pub cache_budget_bytes: u64,
    pub catalog_chunk_count: usize,
    pub catalog_chunk_bytes: u64,
    pub unreferenced_blob_count: Option<usize>,
    pub unreferenced_blob_bytes: Option<u64>,
    pub tier1_protected_bytes: u64,
    pub tier2_protected_bytes: u64,
    pub tier3_evictable_bytes: u64,
    pub pins: Vec<PinRootSummary>,
    pub journals: Vec<JournalRootSummary>,
    pub workspaces: Vec<WorkspaceRootSummary>,
    pub cache: Vec<CacheRootSummary>,
    pub unreadable_journals: Vec<UnreadableJournalSummary>,

    // Internal dense index structures for zero-I/O `preview_drop` and `incidence_matrix`.
    roots: Vec<RootMeta>,
    root_index: HashMap<RootId, usize>,
    chunks: Vec<ChunkMeta>,
}

struct RootMeta {
    id: RootId,
    label: String,
    is_protected: bool,
    distinct_bytes: u64,
    chunks: Vec<usize>,
}

struct ChunkMeta {
    length: u64,
    prot_holders: Vec<usize>,
    cache_holders: Vec<usize>,
}

impl RetentionAnalysis {
    /// Strictly non-creating load from `paths` using `open_store_readonly`.
    pub fn load(
        paths: &StorePaths,
        opts: AnalysisOptions,
        warnings: &WarningCollector,
    ) -> Result<Self> {
        let cfg = LoomConfig::load_for_store(&paths.root)?;
        match open_store_readonly(paths)? {
            StoreOpenState::Absent => Ok(Self::empty(paths.root.clone(), cfg.cache_budget_bytes)),
            StoreOpenState::Ready(ro) => {
                Self::load_from_catalog(paths, &ro.catalog, cfg.cache_budget_bytes, opts, warnings)
            }
            other => Err(other.into_error(paths).unwrap()),
        }
    }

    pub fn empty(store_root: PathBuf, cache_budget_bytes: u64) -> Self {
        Self {
            store_root,
            store_initialized: false,
            cache_budget_bytes,
            catalog_chunk_count: 0,
            catalog_chunk_bytes: 0,
            unreferenced_blob_count: None,
            unreferenced_blob_bytes: None,
            tier1_protected_bytes: 0,
            tier2_protected_bytes: 0,
            tier3_evictable_bytes: 0,
            pins: Vec::new(),
            journals: Vec::new(),
            workspaces: Vec::new(),
            cache: Vec::new(),
            unreadable_journals: Vec::new(),
            roots: Vec::new(),
            root_index: HashMap::new(),
            chunks: Vec::new(),
        }
    }

    pub(crate) fn load_from_catalog(
        paths: &StorePaths,
        cat: &Catalog,
        cache_budget_bytes: u64,
        opts: AnalysisOptions,
        warnings: &WarningCollector,
    ) -> Result<Self> {
        // 1. Load snapshot metadata & advisory usage timestamps.
        let mut snap_info: HashMap<String, (String, u64)> = HashMap::new();
        {
            let mut stmt = cat
                .conn()
                .prepare("SELECT snapshot_id, origin, logical_bytes FROM snapshots")
                .map_err(|e| LoomError::Catalog(e.to_string()))?;
            for r in stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)? as u64,
                    ))
                })
                .map_err(|e| LoomError::Catalog(e.to_string()))?
            {
                let (sid, origin, lb) = r.map_err(|e| LoomError::Catalog(e.to_string()))?;
                snap_info.insert(sid, (origin, lb));
            }
        }

        let mut usage_by_snap: HashMap<String, i64> = HashMap::new();
        {
            let mut stmt = cat
                .conn()
                .prepare("SELECT snapshot_id, last_used_at FROM usage")
                .map_err(|e| LoomError::Catalog(e.to_string()))?;
            for r in stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .map_err(|e| LoomError::Catalog(e.to_string()))?
            {
                let (sid, ts) = r.map_err(|e| LoomError::Catalog(e.to_string()))?;
                usage_by_snap.insert(sid, ts);
            }
        }

        // 2. Load distinct chunks from `snapshot_maps JOIN map_chunks` in one sequential query.
        let mut chunk_id_map: HashMap<ChunkDigest, usize> = HashMap::new();
        let mut chunks: Vec<ChunkMeta> = Vec::new();
        let mut snap_chunk_ids: HashMap<String, Vec<usize>> = HashMap::new();
        {
            let mut seen_per_snap: HashMap<String, HashSet<usize>> = HashMap::new();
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
                        r.get::<_, i64>(2)? as u64,
                    ))
                })
                .map_err(|e| LoomError::Catalog(e.to_string()))?
            {
                let (sid, dv, len) = r.map_err(|e| LoomError::Catalog(e.to_string()))?;
                let arr: [u8; 32] = dv.try_into().map_err(|_| {
                    LoomError::Catalog("corrupt chunk_digest in map_chunks".to_owned())
                })?;
                let cd = ChunkDigest(arr);
                let cid = *chunk_id_map.entry(cd).or_insert_with(|| {
                    let id = chunks.len();
                    chunks.push(ChunkMeta {
                        length: len,
                        prot_holders: Vec::new(),
                        cache_holders: Vec::new(),
                    });
                    id
                });
                if seen_per_snap.entry(sid.clone()).or_default().insert(cid) {
                    snap_chunk_ids.entry(sid).or_default().push(cid);
                }
            }
        }

        let catalog_chunk_count = chunks.len();
        let catalog_chunk_bytes: u64 = chunks.iter().map(|c| c.length).sum();

        // Optional disk scan for unreferenced loose blobs (Tier C only).
        let (unreferenced_blob_count, unreferenced_blob_bytes) = if opts.scan_unreferenced_blobs {
            let blob_store =
                LooseBlobStore::open_readonly(paths.chunks_dir.clone(), paths.tmp_dir.clone());
            let mut cnt = 0usize;
            let mut bytes = 0u64;
            for cd in blob_store.list_all()? {
                if !chunk_id_map.contains_key(&cd) {
                    cnt += 1;
                    let hex = cd.to_hex();
                    let p = paths.chunks_dir.join(&hex[..2]).join(&hex);
                    if let Ok(m) = fs::metadata(&p) {
                        bytes = bytes.saturating_add(m.len());
                    }
                }
            }
            (Some(cnt), Some(bytes))
        } else {
            (None, None)
        };

        // 3. Collect Tier 1 pins (v1-safe read-only query) and sync journals.
        struct LoadedPinRow {
            pin_id: i64,
            snapshot_id: String,
            name: Option<String>,
            state: String,
            pinned_at: i64,
            reason: Option<String>,
        }
        let mut pin_rows: Vec<LoadedPinRow> = Vec::new();
        {
            let sql = if cat.schema_version() >= 2 {
                "SELECT pin_id, snapshot_id, name, state, pinned_at, reason
                 FROM pins ORDER BY name ASC, pin_id ASC"
            } else {
                "SELECT pin_id, snapshot_id, name, state, pinned_at, NULL
                 FROM pins ORDER BY name ASC, pin_id ASC"
            };
            let mut stmt = cat
                .conn()
                .prepare(sql)
                .map_err(|e| LoomError::Catalog(e.to_string()))?;
            for r in stmt
                .query_map([], |r| {
                    Ok(LoadedPinRow {
                        pin_id: r.get(0)?,
                        snapshot_id: r.get(1)?,
                        name: r.get(2)?,
                        state: r.get(3)?,
                        pinned_at: r.get(4)?,
                        reason: r.get(5)?,
                    })
                })
                .map_err(|e| LoomError::Catalog(e.to_string()))?
            {
                pin_rows.push(r.map_err(|e| LoomError::Catalog(e.to_string()))?);
            }
        }

        let mut journal_rows: Vec<(String, String, PathBuf)> = Vec::new();
        let mut unreadable_journals: Vec<UnreadableJournalSummary> = Vec::new();
        for jp in list_journal_files(&paths.journal_dir)? {
            match read_journal_file(&jp) {
                Ok(j) => journal_rows.push((j.op_uuid, j.snapshot_id, j.target_path)),
                Err(e) => {
                    let reason = e.to_string();
                    warnings.push(LoomWarning::UnreadableJournal {
                        path: jp.clone(),
                        reason: reason.clone(),
                    });
                    unreadable_journals.push(UnreadableJournalSummary {
                        path: jp.to_string_lossy().into_owned(),
                        reason,
                    });
                }
            }
        }

        // 4. Verify Tier 2 `lockfile_roots` preserving partial staleness!
        let verified_lf = verify_lockfile_roots_with_collector(cat, warnings)?;
        let mut live_ws_snaps: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut tier2_snap_set: HashSet<String> = HashSet::new();
        for row in &verified_lf.live_rows {
            live_ws_snaps
                .entry(row.lockfile_path.clone())
                .or_default()
                .push(row.snapshot_id.clone());
            tier2_snap_set.insert(row.snapshot_id.clone());
        }
        let mut stale_counts_by_path: BTreeMap<String, usize> = BTreeMap::new();
        for (lp, _) in &verified_lf.stale_keys {
            *stale_counts_by_path.entry(lp.clone()).or_insert(0) += 1;
        }

        let mut tier1_snap_set: HashSet<String> =
            pin_rows.iter().map(|p| p.snapshot_id.clone()).collect();
        for (_, jsid, _) in &journal_rows {
            tier1_snap_set.insert(jsid.clone());
        }

        // 5. Register all roots in dense `roots` table and attach chunk holders.
        let mut roots: Vec<RootMeta> = Vec::new();
        let mut root_index: HashMap<RootId, usize> = HashMap::new();

        let mut add_root = |id: RootId,
                            label: String,
                            is_protected: bool,
                            cids: Vec<usize>|
         -> usize {
            let idx = roots.len();
            let distinct_bytes: u64 = cids.iter().map(|&c| chunks[c].length).sum();
            for &c in &cids {
                if is_protected {
                    chunks[c].prot_holders.push(idx);
                } else {
                    chunks[c].cache_holders.push(idx);
                }
            }
            root_index.insert(id.clone(), idx);
            roots.push(RootMeta {
                id,
                label,
                is_protected,
                distinct_bytes,
                chunks: cids,
            });
            idx
        };

        // Tier 1 pins
        let mut pin_root_indices = Vec::with_capacity(pin_rows.len());
        for p in &pin_rows {
            let rid = RootId::Pin { pin_id: p.pin_id };
            let label = match &p.name {
                Some(n) => format!("pin:{n}"),
                None => format!("pin:{}", &p.snapshot_id[..p.snapshot_id.len().min(12)]),
            };
            let cids = snap_chunk_ids.get(&p.snapshot_id).cloned().unwrap_or_default();
            let idx = add_root(rid, label, true, cids);
            pin_root_indices.push(idx);
        }

        // Tier 1 unpinned journals
        let mut journal_root_indices = Vec::new();
        for (op_uuid, jsid, _) in &journal_rows {
            let already_pinned = pin_rows.iter().any(|p| p.snapshot_id == *jsid);
            if !already_pinned {
                let rid = RootId::Journal {
                    op_uuid: op_uuid.clone(),
                };
                let label = format!("journal:{}", &op_uuid[..op_uuid.len().min(8)]);
                let cids = snap_chunk_ids.get(jsid).cloned().unwrap_or_default();
                let idx = add_root(rid, label, true, cids);
                journal_root_indices.push((idx, op_uuid.clone(), jsid.clone()));
            }
        }

        // Tier 2 live/unreadable workspaces
        let mut ws_root_indices: Vec<(usize, String, Vec<String>)> = Vec::new();
        for (lp, sids) in &live_ws_snaps {
            let rid = RootId::Workspace {
                lockfile_path: PathBuf::from(lp),
            };
            let label = short_workspace_label(Path::new(lp));
            let mut uniq: HashSet<usize> = HashSet::new();
            let mut cids = Vec::new();
            for sid in sids {
                if let Some(sc) = snap_chunk_ids.get(sid) {
                    for &c in sc {
                        if uniq.insert(c) {
                            cids.push(c);
                        }
                    }
                }
            }
            let idx = add_root(rid, label, true, cids);
            ws_root_indices.push((idx, lp.clone(), sids.clone()));
        }

        // Tier 3 evictable cache snapshots
        let mut tier3_sids: Vec<String> = snap_info
            .keys()
            .filter(|sid| !tier1_snap_set.contains(*sid) && !tier2_snap_set.contains(*sid))
            .cloned()
            .collect();
        tier3_sids.sort();
        let mut cache_root_indices: Vec<(usize, String)> = Vec::with_capacity(tier3_sids.len());
        for sid in &tier3_sids {
            let parsed_sid = SnapshotId::parse(sid)?;
            let rid = RootId::Cache {
                snapshot_id: parsed_sid,
            };
            let label = format!("cache:{}", &sid[..sid.len().min(12)]);
            let cids = snap_chunk_ids.get(sid).cloned().unwrap_or_default();
            let idx = add_root(rid, label, false, cids);
            cache_root_indices.push((idx, sid.clone()));
        }

        // 6. Compute exact three-way partition for every root and store-wide tier totals.
        let compute_partition = |root_idx: usize, logical_bytes: u64| -> ChunkPartition {
            let root = &roots[root_idx];
            let mut shared_prot = 0u64;
            let mut shared_cache = 0u64;
            let mut exclusive = 0u64;
            for &cid in &root.chunks {
                let c = &chunks[cid];
                if root.is_protected {
                    let other_prot = c.prot_holders.iter().any(|&h| h != root_idx);
                    if other_prot {
                        shared_prot += c.length;
                    } else if !c.cache_holders.is_empty() {
                        shared_cache += c.length;
                    } else {
                        exclusive += c.length;
                    }
                } else if !c.prot_holders.is_empty() {
                    shared_prot += c.length;
                } else if c.cache_holders.iter().any(|&h| h != root_idx) {
                    shared_cache += c.length;
                } else {
                    exclusive += c.length;
                }
            }
            ChunkPartition {
                logical_bytes,
                distinct_chunk_bytes: root.distinct_bytes,
                shared_with_protected_bytes: shared_prot,
                shared_with_cache_only_bytes: shared_cache,
                exclusive_bytes: exclusive,
            }
        };

        let pins: Vec<PinRootSummary> = pin_rows
            .iter()
            .zip(pin_root_indices.iter())
            .map(|(p, &idx)| {
                let logical = snap_info.get(&p.snapshot_id).map(|(_, l)| *l).unwrap_or(0);
                let usage = match usage_by_snap.get(&p.snapshot_id) {
                    Some(&ts) => UsageFreshness::Recorded { last_used_at: ts },
                    None => UsageFreshness::NeverRecorded,
                };
                PinRootSummary {
                    root_id: roots[idx].id.clone(),
                    pin_id: p.pin_id,
                    snapshot_id: p.snapshot_id.clone(),
                    name: p.name.clone(),
                    state: p.state.clone(),
                    pinned_at: p.pinned_at,
                    reason: p.reason.clone(),
                    usage,
                    partition: compute_partition(idx, logical),
                }
            })
            .collect();

        let journals: Vec<JournalRootSummary> = journal_root_indices
            .iter()
            .map(|(idx, op_uuid, jsid)| {
                let logical = snap_info.get(jsid).map(|(_, l)| *l).unwrap_or(0);
                let target_path = journal_rows
                    .iter()
                    .find(|(o, _, _)| o == op_uuid)
                    .map(|(_, _, p)| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                JournalRootSummary {
                    root_id: roots[*idx].id.clone(),
                    op_uuid: op_uuid.clone(),
                    snapshot_id: jsid.clone(),
                    target_path,
                    partition: compute_partition(*idx, logical),
                }
            })
            .collect();

        let mut workspaces: Vec<WorkspaceRootSummary> = ws_root_indices
            .iter()
            .map(|(idx, lp, sids)| {
                let logical: u64 = sids
                    .iter()
                    .filter_map(|s| snap_info.get(s))
                    .map(|(_, l)| *l)
                    .sum();
                let usage = sids
                    .iter()
                    .filter_map(|s| usage_by_snap.get(s).copied())
                    .max()
                    .map(|last_used_at| UsageFreshness::Recorded { last_used_at })
                    .unwrap_or(UsageFreshness::NeverRecorded);
                let unreadable_reason = verified_lf.unreadable_reasons.get(lp).cloned();
                let retention = if unreadable_reason.is_some() {
                    "retained_conservatively"
                } else {
                    "live"
                };
                let stale_artifact_count = stale_counts_by_path.get(lp).copied().unwrap_or(0);
                WorkspaceRootSummary {
                    root_id: roots[*idx].id.clone(),
                    lockfile_path: lp.clone(),
                    retention,
                    unreadable_reason,
                    live_artifact_count: sids.len(),
                    stale_artifact_count,
                    usage,
                    partition: compute_partition(*idx, logical),
                }
            })
            .collect();

        for (lp, stale_cnt) in &stale_counts_by_path {
            if !live_ws_snaps.contains_key(lp) {
                workspaces.push(WorkspaceRootSummary {
                    root_id: RootId::Workspace {
                        lockfile_path: PathBuf::from(lp),
                    },
                    lockfile_path: lp.clone(),
                    retention: "stale",
                    unreadable_reason: None,
                    live_artifact_count: 0,
                    stale_artifact_count: *stale_cnt,
                    usage: UsageFreshness::NeverRecorded,
                    partition: ChunkPartition::default(),
                });
            }
        }

        let cache: Vec<CacheRootSummary> = cache_root_indices
            .iter()
            .map(|(idx, sid)| {
                let (origin, logical) = snap_info
                    .get(sid)
                    .cloned()
                    .unwrap_or_else(|| ("unknown".to_owned(), 0));
                let band = if origin == "remote_recipe" {
                    CacheBand::BandA
                } else {
                    CacheBand::BandB
                };
                let usage = match usage_by_snap.get(sid) {
                    Some(&ts) => UsageFreshness::Recorded { last_used_at: ts },
                    None => UsageFreshness::NeverRecorded,
                };
                CacheRootSummary {
                    root_id: roots[*idx].id.clone(),
                    snapshot_id: sid.clone(),
                    origin,
                    band,
                    usage,
                    partition: compute_partition(*idx, logical),
                }
            })
            .collect();

        // Store-wide disjoint tier bytes (T1 > T2 > T3).
        let mut t1_bytes = 0u64;
        let mut t2_bytes = 0u64;
        let mut t3_bytes = 0u64;
        for c in &chunks {
            let has_t1 = c.prot_holders.iter().any(|&h| {
                matches!(roots[h].id, RootId::Pin { .. } | RootId::Journal { .. })
            });
            if has_t1 {
                t1_bytes += c.length;
                continue;
            }
            let has_t2 = c
                .prot_holders
                .iter()
                .any(|&h| matches!(roots[h].id, RootId::Workspace { .. }));
            if has_t2 {
                t2_bytes += c.length;
                continue;
            }
            if !c.cache_holders.is_empty() {
                t3_bytes += c.length;
            }
        }

        Ok(Self {
            store_root: paths.root.clone(),
            store_initialized: true,
            cache_budget_bytes,
            catalog_chunk_count,
            catalog_chunk_bytes,
            unreferenced_blob_count,
            unreferenced_blob_bytes,
            tier1_protected_bytes: t1_bytes,
            tier2_protected_bytes: t2_bytes,
            tier3_evictable_bytes: t3_bytes,
            pins,
            journals,
            workspaces,
            cache,
            unreadable_journals,
            roots,
            root_index,
            chunks,
        })
    }

    pub fn partition_for(&self, root_id: &RootId) -> Option<ChunkPartition> {
        if let Some(p) = self.pins.iter().find(|p| &p.root_id == root_id) {
            return Some(p.partition);
        }
        if let Some(j) = self.journals.iter().find(|j| &j.root_id == root_id) {
            return Some(j.partition);
        }
        if let Some(w) = self.workspaces.iter().find(|w| &w.root_id == root_id) {
            return Some(w.partition);
        }
        if let Some(c) = self.cache.iter().find(|c| &c.root_id == root_id) {
            return Some(c.partition);
        }
        None
    }

    /// Resolve a CLI `--what-if-drop <spec>` string into matching root ID(s).
    pub fn resolve_drop_spec(&self, spec: &str) -> Result<Vec<RootId>> {
        if spec == "cache" {
            return Ok(self.cache.iter().map(|c| c.root_id.clone()).collect());
        }
        if let Some(pin_name) = spec.strip_prefix("pin:") {
            let matches: Vec<RootId> = self
                .pins
                .iter()
                .filter(|p| p.name.as_deref() == Some(pin_name))
                .map(|p| p.root_id.clone())
                .collect();
            if !matches.is_empty() {
                return Ok(matches);
            }
            return Err(LoomError::NotFound(format!("pin `{pin_name}`")));
        }
        if spec.starts_with("snap_") {
            let pin_matches: Vec<RootId> = self
                .pins
                .iter()
                .filter(|p| p.snapshot_id == spec)
                .map(|p| p.root_id.clone())
                .collect();
            if !pin_matches.is_empty() {
                return Ok(pin_matches);
            }
            let cache_matches: Vec<RootId> = self
                .cache
                .iter()
                .filter(|c| c.snapshot_id == spec)
                .map(|c| c.root_id.clone())
                .collect();
            if !cache_matches.is_empty() {
                return Ok(cache_matches);
            }
            return Err(LoomError::NotFound(format!("root `{spec}`")));
        }

        // Try exact or canonicalized workspace lockfile path (accepting either dir or loom.lock).
        let p = Path::new(spec);
        let mut candidates: Vec<PathBuf> = vec![p.to_path_buf()];
        if let Ok(canon) = fs::canonicalize(p) {
            candidates.push(canon.clone());
            if canon.is_dir() {
                candidates.push(canon.join("loom.lock"));
            }
        }
        if p.is_dir() {
            candidates.push(p.join("loom.lock"));
        }
        for cand in &candidates {
            let cand_s = cand.to_string_lossy();
            if let Some(ws) = self.workspaces.iter().find(|w| w.lockfile_path == cand_s) {
                return Ok(vec![ws.root_id.clone()]);
            }
        }

        // Fallback: bare pin name or short workspace label.
        let pin_matches: Vec<RootId> = self
            .pins
            .iter()
            .filter(|p| p.name.as_deref() == Some(spec))
            .map(|p| p.root_id.clone())
            .collect();
        if !pin_matches.is_empty() {
            return Ok(pin_matches);
        }

        Err(LoomError::NotFound(format!(
            "retention root `{spec}` (use `pin:<name>`, `snap_<ULID>`, a `loom.lock` path, or `cache`)"
        )))
    }

    /// Exact in-memory evaluation of union drop `newly_eligible(S)` (RFC 0006 §1).
    pub fn preview_drop(&self, selected: &[RootId], prune_cache: bool) -> CleanupPreview {
        let mut selected_set: HashSet<usize> = HashSet::new();
        let mut dedup_roots: Vec<RootId> = Vec::new();
        let mut seen_ids: HashSet<RootId> = HashSet::new();

        for rid in selected {
            if let Some(&idx) = self.root_index.get(rid) {
                selected_set.insert(idx);
            }
            if seen_ids.insert(rid.clone()) {
                dedup_roots.push(rid.clone());
            }
        }
        if prune_cache {
            for (idx, r) in self.roots.iter().enumerate() {
                if !r.is_protected {
                    selected_set.insert(idx);
                }
            }
        }

        // Union of chunks touched by selected roots.
        let mut touched: HashSet<usize> = HashSet::new();
        for &ridx in &selected_set {
            for &cid in &self.roots[ridx].chunks {
                touched.insert(cid);
            }
        }

        let mut newly_unreachable_bytes = 0u64;
        let mut newly_unreachable_chunks = 0usize;
        let mut newly_demoted_to_cache_bytes = 0u64;
        let mut still_protected_bytes = 0u64;
        let mut blocking_set: BTreeSet<RootId> = BTreeSet::new();

        for cid in touched {
            let c = &self.chunks[cid];
            let rem_prot: Vec<usize> = c
                .prot_holders
                .iter()
                .copied()
                .filter(|h| !selected_set.contains(h))
                .collect();
            let rem_cache = c.cache_holders.iter().any(|h| !selected_set.contains(h));

            if rem_prot.is_empty() && !rem_cache {
                newly_unreachable_bytes += c.length;
                newly_unreachable_chunks += 1;
            } else if rem_prot.is_empty() && rem_cache {
                if !c.prot_holders.is_empty() {
                    newly_demoted_to_cache_bytes += c.length;
                }
            } else {
                still_protected_bytes += c.length;
                for h in rem_prot {
                    blocking_set.insert(self.roots[h].id.clone());
                }
            }
        }

        CleanupPreview {
            selected_roots: dedup_roots,
            prune_cache,
            newly_unreachable_bytes,
            newly_unreachable_chunks,
            newly_demoted_to_cache_bytes,
            still_protected_bytes,
            blocking_protected_roots: blocking_set.into_iter().collect(),
            blocked_by_unreadable_journals: self.unreadable_journals.clone(),
        }
    }

    /// Deterministic disjoint chunk-set incidence matrix with column capping (RFC 0006 §4).
    pub fn incidence_matrix(
        &self,
        focus: Option<&RootId>,
        max_columns: usize,
    ) -> IncidenceMatrix {
        let cap = max_columns.max(2);
        let focus_idx = focus.and_then(|f| self.root_index.get(f).copied());

        let cache_indices: Vec<usize> = self
            .roots
            .iter()
            .enumerate()
            .filter(|(_, r)| !r.is_protected)
            .map(|(i, _)| i)
            .collect();
        let has_cache = !cache_indices.is_empty();

        let mut prot_indices: Vec<usize> = self
            .roots
            .iter()
            .enumerate()
            .filter(|(_, r)| r.is_protected)
            .map(|(i, _)| i)
            .collect();

        // Compute overlap bytes with focus root if present.
        let focus_chunk_set: HashSet<usize> = focus_idx
            .map(|fi| self.roots[fi].chunks.iter().copied().collect())
            .unwrap_or_default();

        let mut ordered_prot: Vec<usize> = Vec::new();
        if let Some(fi) = focus_idx
            && self.roots[fi].is_protected
        {
            ordered_prot.push(fi);
            prot_indices.retain(|&i| i != fi);
        }

        prot_indices.sort_by(|&a, &b| {
            let ov_a: u64 = if focus_idx.is_some() {
                self.roots[a]
                    .chunks
                    .iter()
                    .filter(|c| focus_chunk_set.contains(c))
                    .map(|&c| self.chunks[c].length)
                    .sum()
            } else {
                0
            };
            let ov_b: u64 = if focus_idx.is_some() {
                self.roots[b]
                    .chunks
                    .iter()
                    .filter(|c| focus_chunk_set.contains(c))
                    .map(|&c| self.chunks[c].length)
                    .sum()
            } else {
                0
            };
            ov_b
                .cmp(&ov_a)
                .then_with(|| self.roots[b].distinct_bytes.cmp(&self.roots[a].distinct_bytes))
                .then_with(|| self.roots[a].label.cmp(&self.roots[b].label))
        });
        ordered_prot.extend(prot_indices);

        let prot_budget = if has_cache { cap.saturating_sub(1) } else { cap };
        let mut columns: Vec<IncidenceColumn> = Vec::new();
        let mut root_to_col: Vec<Option<usize>> = vec![None; self.roots.len()];

        if ordered_prot.len() <= prot_budget {
            for ridx in ordered_prot {
                let col_idx = columns.len();
                columns.push(column_for_root(&self.roots[ridx]));
                root_to_col[ridx] = Some(col_idx);
            }
        } else {
            let individual = prot_budget.saturating_sub(1);
            for &ridx in &ordered_prot[..individual] {
                let col_idx = columns.len();
                columns.push(column_for_root(&self.roots[ridx]));
                root_to_col[ridx] = Some(col_idx);
            }
            let collapsed = &ordered_prot[individual..];
            let other_col = columns.len();
            columns.push(IncidenceColumn {
                id: "other_protected".to_owned(),
                label: format!("other ({})", collapsed.len()),
                kind: IncidenceColumnKind::OtherProtected {
                    count: collapsed.len(),
                },
            });
            for &ridx in collapsed {
                root_to_col[ridx] = Some(other_col);
            }
        }

        if has_cache {
            let cache_col = columns.len();
            columns.push(IncidenceColumn {
                id: "cache".to_owned(),
                label: "cache".to_owned(),
                kind: IncidenceColumnKind::Cache {
                    count: cache_indices.len(),
                },
            });
            for ridx in cache_indices {
                root_to_col[ridx] = Some(cache_col);
            }
        }

        let col_count = columns.len();
        let mut by_mask: HashMap<Vec<bool>, (usize, u64)> = HashMap::new();
        for c in &self.chunks {
            let mut mask = vec![false; col_count];
            for &h in c.prot_holders.iter().chain(c.cache_holders.iter()) {
                if let Some(col) = root_to_col[h] {
                    mask[col] = true;
                }
            }
            let entry = by_mask.entry(mask).or_insert((0, 0));
            entry.0 += 1;
            entry.1 += c.length;
        }

        let mut rows: Vec<IncidenceRow> = by_mask
            .into_iter()
            .map(|(holders, (chunk_count, chunk_bytes))| IncidenceRow {
                holders,
                chunk_count,
                chunk_bytes,
            })
            .collect();

        rows.sort_by(|a, b| {
            let pop_a = a.holders.iter().filter(|&&x| x).count();
            let pop_b = b.holders.iter().filter(|&&x| x).count();
            pop_b
                .cmp(&pop_a)
                .then_with(|| b.chunk_bytes.cmp(&a.chunk_bytes))
                .then_with(|| b.holders.cmp(&a.holders))
        });

        let total_chunk_bytes: u64 = rows.iter().map(|r| r.chunk_bytes).sum();
        IncidenceMatrix {
            columns,
            rows,
            total_chunk_bytes,
        }
    }

    pub fn now_unix(&self) -> i64 {
        unix_now()
    }
}

fn column_for_root(r: &RootMeta) -> IncidenceColumn {
    let (id, kind) = match &r.id {
        RootId::Workspace { lockfile_path } => (
            format!("ws:{}", lockfile_path.display()),
            IncidenceColumnKind::Workspace,
        ),
        RootId::Pin { pin_id } => (format!("pin:{pin_id}"), IncidenceColumnKind::Pin),
        RootId::Journal { op_uuid } => (
            format!("journal:{op_uuid}"),
            IncidenceColumnKind::Journal,
        ),
        RootId::Cache { snapshot_id } => (
            format!("cache:{snapshot_id}"),
            IncidenceColumnKind::Cache { count: 1 },
        ),
    };
    IncidenceColumn {
        id,
        label: r.label.clone(),
        kind,
    }
}

pub fn short_workspace_label(lockfile_path: &Path) -> String {
    lockfile_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| lockfile_path.display().to_string())
}

/// Workspace-scoped Tier A storage partition computed strictly from SQLite indexes
/// without reading unrelated `loom.lock` files on disk or naming external projects (RFC 0005 §4 & RFC 0006 §3).
#[derive(Debug, Clone, Default, Serialize)]
pub struct WorkspaceStorageAccounting {
    pub partition: ChunkPartition,
    pub other_protected_holder_count: usize,
}

pub fn compute_workspace_storage_accounting(
    cat: &Catalog,
    workspace_lockfile_path: Option<&str>,
    workspace_snapshot_ids: &[String],
    logical_bytes: u64,
) -> Result<WorkspaceStorageAccounting> {
    if workspace_snapshot_ids.is_empty() {
        return Ok(WorkspaceStorageAccounting {
            partition: ChunkPartition {
                logical_bytes,
                ..ChunkPartition::default()
            },
            other_protected_holder_count: 0,
        });
    }

    // 1. Collect distinct chunks belonging to this workspace's locked snapshots.
    let mut ws_chunks: HashMap<[u8; 32], u64> = HashMap::new();
    let mut ws_snap_set: HashSet<&str> = HashSet::new();
    for sid in workspace_snapshot_ids {
        ws_snap_set.insert(sid.as_str());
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
            .query_map(rusqlite::params![sid], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)? as u64))
            })
            .map_err(|e| LoomError::Catalog(e.to_string()))?
        {
            let (dv, len) = r.map_err(|e| LoomError::Catalog(e.to_string()))?;
            let arr: [u8; 32] = dv.try_into().map_err(|_| {
                LoomError::Catalog("corrupt chunk_digest in map_chunks".to_owned())
            })?;
            ws_chunks.insert(arr, len);
        }
    }

    let distinct_chunk_bytes: u64 = ws_chunks.values().copied().sum();

    // 2. For each chunk in `ws_chunks`, query which snapshots hold it via `idx_map_chunks_chunk`
    //    and `idx_snapshot_maps_map` — strictly bounded to this workspace's chunks!
    let mut prot_pin_snaps: HashMap<String, Vec<i64>> = HashMap::new();
    {
        let mut stmt = cat
            .conn()
            .prepare("SELECT pin_id, snapshot_id FROM pins")
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        for r in stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| LoomError::Catalog(e.to_string()))?
        {
            let (pid, sid) = r.map_err(|e| LoomError::Catalog(e.to_string()))?;
            prot_pin_snaps.entry(sid).or_default().push(pid);
        }
    }

    let mut other_ws_by_snap: HashMap<String, Vec<String>> = HashMap::new();
    {
        let mut stmt = cat
            .conn()
            .prepare("SELECT DISTINCT lockfile_path, snapshot_id FROM lockfile_roots")
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        for r in stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| LoomError::Catalog(e.to_string()))?
        {
            let (lp, sid) = r.map_err(|e| LoomError::Catalog(e.to_string()))?;
            if workspace_lockfile_path != Some(lp.as_str()) {
                other_ws_by_snap.entry(sid).or_default().push(lp);
            }
        }
    }

    let mut shared_prot = 0u64;
    let mut shared_cache = 0u64;
    let mut exclusive = 0u64;
    let mut other_prot_holders: HashSet<String> = HashSet::new();

    let mut holder_stmt = cat
        .conn()
        .prepare_cached(
            "SELECT DISTINCT sm.snapshot_id
             FROM map_chunks mc
             JOIN snapshot_maps sm ON sm.map_kind = mc.map_kind AND sm.map_digest = mc.map_digest
             WHERE mc.chunk_digest = ?1",
        )
        .map_err(|e| LoomError::Catalog(e.to_string()))?;

    for (cd, &len) in &ws_chunks {
        let mut has_other_prot = false;
        let mut has_cache = false;
        for r in holder_stmt
            .query_map(rusqlite::params![cd.as_slice()], |r| r.get::<_, String>(0))
            .map_err(|e| LoomError::Catalog(e.to_string()))?
        {
            let sid = r.map_err(|e| LoomError::Catalog(e.to_string()))?;
            let is_pinned = if let Some(pids) = prot_pin_snaps.get(&sid) {
                for pid in pids {
                    other_prot_holders.insert(format!("pin:{pid}"));
                }
                true
            } else {
                false
            };
            let is_other_ws = if let Some(lps) = other_ws_by_snap.get(&sid) {
                for lp in lps {
                    other_prot_holders.insert(format!("ws:{lp}"));
                }
                true
            } else {
                false
            };
            if is_pinned || is_other_ws {
                has_other_prot = true;
            } else if !ws_snap_set.contains(sid.as_str()) {
                // Held by another snapshot that is neither pinned nor another workspace -> Tier 3 cache.
                has_cache = true;
            }
        }
        if has_other_prot {
            shared_prot += len;
        } else if has_cache {
            shared_cache += len;
        } else {
            exclusive += len;
        }
    }

    Ok(WorkspaceStorageAccounting {
        partition: ChunkPartition {
            logical_bytes,
            distinct_chunk_bytes,
            shared_with_protected_bytes: shared_prot,
            shared_with_cache_only_bytes: shared_cache,
            exclusive_bytes: exclusive,
        },
        other_protected_holder_count: other_prot_holders.len(),
    })
}

/// Helper to keep unused-import noise down when callers inspect legacy `WorkspaceLockState`.
pub fn _lock_state_is_unreadable(state: &WorkspaceLockState) -> bool {
    matches!(state, WorkspaceLockState::Unreadable { .. })
}

/// Convert legacy `UnreadableJournalEntry` into `UnreadableJournalSummary`.
pub fn summarize_unreadable_journal(e: &UnreadableJournalEntry) -> UnreadableJournalSummary {
    UnreadableJournalSummary {
        path: e.path.to_string_lossy().into_owned(),
        reason: e.reason.clone(),
    }
}
