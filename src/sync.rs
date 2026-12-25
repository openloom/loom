use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::blob::LooseBlobStore;
use crate::catalog::{Catalog, ExclusiveLock, SnapshotRow, StorePaths, unix_now};
use crate::chunker::chunk_and_store_file;
use crate::error::{LoomError, Result};
use crate::fs_meta::{
    DirIdentity, DroppedMetadata, FileIdentity, SwapOutcome, atomic_swap_dirs,
    available_space_bytes, check_host_metadata, check_structural_mode_and_flags,
    dir_identity_no_follow, file_identity_from_handle, file_identity_no_follow, rename_noreplace,
    sync_dir_barrier, sync_dir_regular, sync_file_regular, verify_local_filesystem,
};
use crate::journal::{
    JournalPhase, SwapStrategy, SyncJournal, journal_file_path, list_journal_files,
    read_journal_file, remove_journal, validate_op_uuid, write_journal_atomic,
};
use crate::meta::{MetaPin, PinState, remove_meta_file, write_meta_atomic};
use crate::ops::{
    BuiltIngest, CheckoutReport, build_meta_from_built, current_meta_generation,
    materialize_tree_into_dir, open_file_no_follow, unix_executable_flag,
};
use crate::wire::{
    ChunkMap, FileDigest, MAX_TREE_DEPTH, MapDigest, SnapshotId, Tree, TreeDigest, TreeEntry,
    TreeEntryKind, validate_identifier, validate_tier_a_name, validate_tree_symlinks,
    validate_wire_symlink_target,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashPoint {
    AfterChunks,
    AfterMeta,
    AfterJournalPreparing,
    AfterDbCommit,
    AfterMkdirStageBeforeJournal,
    MidStaging,
    AfterStaged,
    AfterOrigToBackup,
    AfterSwapBeforeJournalUpdate,
    AfterSwapBeforeFinalize,
    AfterFinalizeBeforeBackupDelete,
    MidBackupDelete,
}

pub type RescanHook = Box<dyn FnOnce(&Path) + Send>;

#[derive(Default)]
pub struct SyncOptions {
    pub name: Option<String>,
    pub reason: Option<String>,
    pub allow_lossy_metadata: bool,
    /// Test-only: force Path B (`two_rename_posix`) even on APFS/Linux with atomic swap.
    pub force_two_rename: bool,
    /// Test-only: deterministic crash injection point.
    pub crash_at: Option<CrashPoint>,
    /// Test-only: callback invoked right before final quiescence rescan (to simulate concurrent mutation).
    pub before_final_rescan: Option<RescanHook>,
}

#[derive(Debug, Clone)]
pub struct SyncReport {
    pub op_uuid: String,
    pub snapshot_id: SnapshotId,
    pub root_tree_digest: TreeDigest,
    pub pin_name: Option<String>,
    pub swap_strategy: SwapStrategy,
    pub logical_bytes: u64,
    pub new_chunk_bytes: u64,
    pub reused_chunk_bytes: u64,
    pub checkout: CheckoutReport,
    pub dropped_metadata_count: usize,
    pub elapsed_ms: u128,
}

#[derive(Debug, Clone)]
pub enum RecoveryAction {
    AbortedOriginalIntact { op_uuid: String, target: PathBuf },
    RestoredBackup { op_uuid: String, target: PathBuf },
    FinalizedInstalledStage { op_uuid: String, target: PathBuf, snapshot_id: String },
    ResumedBackupCleanup { op_uuid: String, target: PathBuf },
    Ambiguous { op_uuid: String, summary: String, help: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CapturedEntry {
    kind: CapturedKind,
    identity: FileIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CapturedKind {
    Directory,
    File { executable: bool },
    Symlink { target: String },
}

/// Execute `loom sync <dir> [--name <tag>] [--allow-lossy-metadata]` per RFC 0003.
pub fn sync_directory(
    paths: &StorePaths,
    target_dir: &Path,
    mut opts: SyncOptions,
) -> Result<SyncReport> {
    let started = Instant::now();
    if let Some(ref tag) = opts.name {
        validate_identifier(tag)?;
    }
    let normalized_reason = match opts.reason.as_deref() {
        Some(r) => {
            if opts.name.is_none() {
                return Err(LoomError::InvalidIdentifier {
                    value: "--reason".to_owned(),
                    reason: "`--reason` requires `--name` on `loom sync` (unnamed sync snapshots are Tier 3 cache, not pins)".to_owned(),
                });
            }
            Some(crate::meta::validate_pin_reason(r)?)
        }
        None => None,
    };

    let lock = paths.acquire_exclusive()?;
    run_startup_recovery_if_needed(paths, &lock)?;
    let mut cat = Catalog::open_writable(&paths.catalog_path)?;

    if let Some(ref tag) = opts.name
        && cat.pin_name_is_taken(tag)?
    {
        return Err(LoomError::PinAlreadyExists { name: tag.clone() });
    }

    // 1. Pre-flight target & parent checks (RFC 0003 §3).
    let (canonical_parent, target_name, abs_target, parent_identity, source_identity) =
        validate_sync_target_root(paths, target_dir)?;

    let blob_store = LooseBlobStore::new(paths.chunks_dir.clone(), paths.tmp_dir.clone())?;

    // 2. No-follow traversal, precondition & three-class metadata inspection,
    //    Stage 1 & Stage 2 quiescence checks, and chunking into BlobStore.
    let (built, captured_snapshot, dropped_meta) =
        walk_validate_and_chunk_for_sync(&abs_target, source_identity.dev, opts.allow_lossy_metadata, &blob_store)?;

    for d in &dropped_meta {
        crate::diag::emit_warning(crate::diag::LoomWarning::DroppedSyncMetadata {
            class: d.class,
            rel_path: d.rel_path.clone(),
            detail: d.detail.clone(),
        });
    }

    maybe_crash(opts.crash_at, CrashPoint::AfterChunks)?;

    // 3. Strict 4-step Commit-Before-Touch (RFC 0003 §5):
    //    (1) chunks (done) -> (2) .meta -> (3) .loom-journal (phase = "preparing") -> (4) SQLite last.
    let op_uuid = uuid::Uuid::now_v7().to_string();
    let snapshot_id = SnapshotId::generate();
    let now = unix_now();
    let snap = SnapshotRow {
        snapshot_id: snapshot_id.clone(),
        root_tree_digest: built.root_tree_digest,
        origin: "local_sync".to_owned(),
        created_at: now,
        logical_bytes: built.logical_bytes,
        recipe_digest: None,
        source_summary: Some(abs_target.display().to_string()),
    };

    let reserved_pin = opts.name.as_ref().map(|tag| MetaPin {
        name: Some(tag.clone()),
        state: PinState::Reserved,
        op_uuid: Some(op_uuid.clone()),
        pinned_at: now,
        reason: normalized_reason.clone(),
    });
    let initial_meta_pins: Vec<MetaPin> = reserved_pin.iter().cloned().collect();
    let export = build_meta_from_built(&snap, &built, initial_meta_pins, 1);
    write_meta_atomic(&paths.tmp_dir, &paths.snapshots_dir, &export)?;
    maybe_crash(opts.crash_at, CrashPoint::AfterMeta)?;

    let initial_strategy = if opts.force_two_rename || cfg!(windows) {
        if cfg!(windows) {
            SwapStrategy::TwoRenameWindows
        } else {
            SwapStrategy::TwoRenamePosix
        }
    } else {
        SwapStrategy::AtomicExchange
    };
    let stage_name = format!(".loom-stage-{op_uuid}");
    let backup_name = match initial_strategy {
        SwapStrategy::AtomicExchange => stage_name.clone(),
        SwapStrategy::TwoRenamePosix | SwapStrategy::TwoRenameWindows => {
            format!(".loom-backup-{op_uuid}")
        }
    };

    let mut journal = SyncJournal {
        schema_version: 1,
        op_uuid: op_uuid.clone(),
        phase: JournalPhase::Preparing,
        swap_strategy: initial_strategy,
        target_path: abs_target.clone(),
        parent_path: canonical_parent.clone(),
        stage_name,
        backup_name,
        parent_identity,
        source_identity: source_identity.clone(),
        stage_identity: None,
        snapshot_id: snapshot_id.to_string(),
        root_tree_digest: built.root_tree_digest.to_canonical(),
        reserved_tag: opts.name.clone(),
        allow_lossy_metadata: opts.allow_lossy_metadata,
        created_at_unix: now,
    };

    write_journal_atomic(&paths.tmp_dir, &paths.journal_dir, &journal)?;
    maybe_crash(opts.crash_at, CrashPoint::AfterJournalPreparing)?;

    // Step 4: Commit SQLite LAST.
    cat.commit_snapshot(
        &snap,
        &built.trees,
        &built.maps,
        &built.snapshot_maps,
        reserved_pin.as_ref(),
    )?;
    maybe_crash(opts.crash_at, CrashPoint::AfterDbCommit)?;

    // 4. Pre-flight free-space guardrail (`estimated_stage_bytes + 5%`, RFC 0003 §6).
    let avail = available_space_bytes(&canonical_parent)?;
    let required = built
        .logical_bytes
        .saturating_add(built.logical_bytes / 20)
        .saturating_add(64 * 1024);
    if avail < required {
        abort_before_swap(paths, &mut cat, &journal)?;
        return Err(LoomError::InsufficientSpace {
            path: abs_target,
            required_bytes: required,
            available_bytes: avail,
        });
    }

    // 5. Same-volume sibling staging (RFC 0003 §6).
    let stage_path = journal.stage_path();
    fs::create_dir(&stage_path)?;
    maybe_crash(opts.crash_at, CrashPoint::AfterMkdirStageBeforeJournal)?;
    let stage_id = dir_identity_no_follow(&stage_path)?
        .ok_or_else(|| LoomError::Io(io::Error::other("staged directory missing identity")))?;
    journal.stage_identity = Some(stage_id);
    journal.phase = JournalPhase::Staging;
    write_journal_atomic(&paths.tmp_dir, &paths.journal_dir, &journal)?;

    let mut checkout_report = CheckoutReport::new(built.root_tree_digest, Some(snapshot_id.clone()));

    // Per RFC 0003 §6 Step 4: ALWAYS verify staged file digests (including cloned single-chunk files!).
    if let Err(e) = materialize_tree_into_dir(
        &cat,
        &blob_store,
        Some(&snapshot_id),
        built.root_tree_digest,
        &stage_path,
        true,
        &mut checkout_report,
    ) {
        let _ = fs::remove_dir_all(&stage_path);
        let _ = abort_before_swap(paths, &mut cat, &journal);
        return Err(e);
    }
    maybe_crash(opts.crash_at, CrashPoint::MidStaging)?;

    // Sync staged files and directories + barrier on `stage_path`.
    sync_tree_recursive(&stage_path)?;
    sync_dir_barrier(&stage_path)?;

    // Test hook for concurrent mutation right before final quiescence rescan.
    if let Some(cb) = opts.before_final_rescan.take() {
        cb(&abs_target);
    }

    // 6. Stage 3 full final quiescence rescan before swap (RFC 0003 §4).
    if let Err(detail) = verify_quiescence(&abs_target, source_identity.dev, &captured_snapshot) {
        let _ = fs::remove_dir_all(&stage_path);
        let _ = sync_dir_barrier(&canonical_parent);
        abort_before_swap(paths, &mut cat, &journal)?;
        return Err(LoomError::QuiescenceViolation {
            path: abs_target,
            detail,
        });
    }

    journal.phase = JournalPhase::Staged;
    write_journal_atomic(&paths.tmp_dir, &paths.journal_dir, &journal)?;
    sync_dir_barrier(&canonical_parent)?;
    maybe_crash(opts.crash_at, CrashPoint::AfterStaged)?;

    // 7. Execute Swap (RFC 0003 §8).
    let target_in_parent = canonical_parent.join(&target_name);
    if journal.swap_strategy == SwapStrategy::AtomicExchange {
        match atomic_swap_dirs(&target_in_parent, &stage_path)? {
            SwapOutcome::Swapped => {
                maybe_crash(opts.crash_at, CrashPoint::AfterSwapBeforeJournalUpdate)?;
                journal.phase = JournalPhase::Swapped;
                write_journal_atomic(&paths.tmp_dir, &paths.journal_dir, &journal)?;
                sync_dir_barrier(&canonical_parent)?;
            }
            SwapOutcome::Unsupported => {
                // Rewrite strategy & backup_name BEFORE attempting Path B!
                journal.swap_strategy = SwapStrategy::TwoRenamePosix;
                journal.backup_name = format!(".loom-backup-{op_uuid}");
                write_journal_atomic(&paths.tmp_dir, &paths.journal_dir, &journal)?;
                execute_two_rename_swap(
                    paths,
                    &mut cat,
                    &mut journal,
                    &target_in_parent,
                    opts.crash_at,
                )?;
            }
        }
    } else {
        execute_two_rename_swap(
            paths,
            &mut cat,
            &mut journal,
            &target_in_parent,
            opts.crash_at,
        )?;
    }

    maybe_crash(opts.crash_at, CrashPoint::AfterSwapBeforeFinalize)?;

    // 8. Post-Swap Finalization (RFC 0003 §8).
    if let Some(ref tag) = opts.name {
        let active_pin = MetaPin {
            name: Some(tag.clone()),
            state: PinState::Active,
            op_uuid: None,
            pinned_at: now,
            reason: normalized_reason.clone(),
        };
        let next_gen = current_meta_generation(&paths.snapshots_dir, &snapshot_id) + 1;
        let final_export = cat.build_meta_export(&snapshot_id, next_gen, Some(vec![active_pin]))?;
        write_meta_atomic(&paths.tmp_dir, &paths.snapshots_dir, &final_export)?;
        cat.activate_reserved_pin(&op_uuid)?;
    }
    journal.phase = JournalPhase::Finalized;
    write_journal_atomic(&paths.tmp_dir, &paths.journal_dir, &journal)?;
    maybe_crash(opts.crash_at, CrashPoint::AfterFinalizeBeforeBackupDelete)?;

    // 9. Backup verification (RFC 0003 §8 Post-Swap Step 3) & cleanup.
    let backup_path = journal.backup_path();
    if dir_identity_no_follow(&backup_path)? == Some(journal.source_identity.clone()) {
        if let Err(reason) = verify_backup_unchanged(
            &backup_path,
            built.root_tree_digest,
            opts.allow_lossy_metadata,
        ) {
            return Err(LoomError::AmbiguousRecovery {
                op_uuid: op_uuid.clone(),
                summary: format!(
                    "backup directory `{}` changed during swap window: {reason}",
                    backup_path.display()
                ),
                help: format!(
                    "Backup `{}` was preserved untouched. Inspect it and run `loom recover --ack-manual {op_uuid}` once resolved.",
                    backup_path.display()
                ),
            });
        }
        journal.phase = JournalPhase::CleaningBackup;
        write_journal_atomic(&paths.tmp_dir, &paths.journal_dir, &journal)?;
        maybe_crash(opts.crash_at, CrashPoint::MidBackupDelete)?;

        fs::remove_dir_all(&backup_path)?;
        sync_dir_barrier(&canonical_parent)?;
    }

    // Step 6: For unnamed sync, unlink temporary `.meta` AFTER backup deletion, right before deleting journal!
    if opts.name.is_none() {
        remove_meta_file(&paths.snapshots_dir, &snapshot_id)?;
    }
    remove_journal(&paths.journal_dir, &op_uuid)?;

    // Opportunistic bounded auto-GC runs ONLY after post-swap journal deletion, reusing held LOCK_EX.
    crate::retention::opportunistic_auto_gc_locked(
        paths,
        &mut cat,
        &blob_store,
        Some(snapshot_id.clone()),
    )?;

    Ok(SyncReport {
        op_uuid,
        snapshot_id,
        root_tree_digest: built.root_tree_digest,
        pin_name: opts.name,
        swap_strategy: journal.swap_strategy,
        logical_bytes: built.logical_bytes,
        new_chunk_bytes: built.new_chunk_bytes,
        reused_chunk_bytes: built.reused_chunk_bytes,
        checkout: checkout_report,
        dropped_metadata_count: dropped_meta.len(),
        elapsed_ms: started.elapsed().as_millis(),
    })
}

fn execute_two_rename_swap(
    paths: &StorePaths,
    cat: &mut Catalog,
    journal: &mut SyncJournal,
    target_path: &Path,
    crash_at: Option<CrashPoint>,
) -> Result<()> {
    let stage_path = journal.stage_path();
    let backup_path = journal.backup_path();

    rename_noreplace(target_path, &backup_path)?;
    journal.phase = JournalPhase::OrigMovedToBackup;
    write_journal_atomic(&paths.tmp_dir, &paths.journal_dir, journal)?;
    sync_dir_barrier(&journal.parent_path)?;
    maybe_crash(crash_at, CrashPoint::AfterOrigToBackup)?;

    if let Err(e) = rename_noreplace(&stage_path, target_path) {
        // Attempt clean rollback `backup -> target` and clean up stage/pin/meta/journal if restored.
        if fs::rename(&backup_path, target_path).is_ok() {
            let _ = sync_dir_barrier(&journal.parent_path);
            let _ = fs::remove_dir_all(&stage_path);
            let _ = sync_dir_barrier(&journal.parent_path);
            let _ = abort_before_swap(paths, cat, journal);
        }
        return Err(e);
    }

    maybe_crash(crash_at, CrashPoint::AfterSwapBeforeJournalUpdate)?;
    journal.phase = JournalPhase::Swapped;
    write_journal_atomic(&paths.tmp_dir, &paths.journal_dir, journal)?;
    sync_dir_barrier(&journal.parent_path)?;
    Ok(())
}

fn abort_before_swap(
    paths: &StorePaths,
    cat: &mut Catalog,
    journal: &SyncJournal,
) -> Result<()> {
    cat.release_reserved_pin(&journal.op_uuid)?;
    let sid = SnapshotId::parse(&journal.snapshot_id)?;
    if cat.list_pins_for_snapshot(&sid)?.is_empty() {
        remove_meta_file(&paths.snapshots_dir, &sid)?;
    }
    remove_journal(&paths.journal_dir, &journal.op_uuid)?;
    Ok(())
}

fn maybe_crash(configured: Option<CrashPoint>, current: CrashPoint) -> Result<()> {
    if configured == Some(current) {
        let name = match current {
            CrashPoint::AfterChunks => "after_chunks",
            CrashPoint::AfterMeta => "after_meta",
            CrashPoint::AfterJournalPreparing => "after_journal_preparing",
            CrashPoint::AfterDbCommit => "after_db_commit",
            CrashPoint::AfterMkdirStageBeforeJournal => "after_mkdir_stage_before_journal",
            CrashPoint::MidStaging => "mid_staging",
            CrashPoint::AfterStaged => "after_staged",
            CrashPoint::AfterOrigToBackup => "after_orig_to_backup",
            CrashPoint::AfterSwapBeforeJournalUpdate => "after_swap_before_journal_update",
            CrashPoint::AfterSwapBeforeFinalize => "after_swap_before_finalize",
            CrashPoint::AfterFinalizeBeforeBackupDelete => "after_finalize_before_backup_delete",
            CrashPoint::MidBackupDelete => "mid_backup_delete",
        };
        return Err(LoomError::InjectedCrash(name));
    }
    Ok(())
}

/// Startup recovery check invoked under an already-held `ExclusiveLock` (RFC 0003 §1 & §10).
/// Emits structured [`crate::diag::LoomWarning`] notices for States 1–3; returns
/// `Err(AmbiguousRecovery)` on State 4.
pub fn run_startup_recovery_if_needed(
    paths: &StorePaths,
    lock: &ExclusiveLock,
) -> Result<Vec<RecoveryAction>> {
    let journals = list_journal_files(&paths.journal_dir)?;
    if journals.is_empty() {
        return Ok(Vec::new());
    }
    let actions = recover_all_journals_locked(paths, lock, false)?;
    let mut first_ambiguous: Option<LoomError> = None;
    for action in &actions {
        match action {
            RecoveryAction::AbortedOriginalIntact { op_uuid, target } => {
                crate::diag::emit_warning(crate::diag::LoomWarning::StartupRecoveryApplied {
                    op_uuid: op_uuid.clone(),
                    target: target.clone(),
                    summary: "aborted interrupted sync (original directory intact)".to_owned(),
                });
            }
            RecoveryAction::RestoredBackup { op_uuid, target } => {
                crate::diag::emit_warning(crate::diag::LoomWarning::StartupRecoveryApplied {
                    op_uuid: op_uuid.clone(),
                    target: target.clone(),
                    summary: "restored original directory from backup".to_owned(),
                });
            }
            RecoveryAction::FinalizedInstalledStage {
                op_uuid,
                target,
                snapshot_id,
            } => {
                crate::diag::emit_warning(crate::diag::LoomWarning::StartupRecoveryApplied {
                    op_uuid: op_uuid.clone(),
                    target: target.clone(),
                    summary: format!("finalized interrupted sync (snapshot {snapshot_id})"),
                });
            }
            RecoveryAction::ResumedBackupCleanup { op_uuid, target } => {
                crate::diag::emit_warning(crate::diag::LoomWarning::StartupRecoveryApplied {
                    op_uuid: op_uuid.clone(),
                    target: target.clone(),
                    summary: "completed backup cleanup".to_owned(),
                });
            }
            RecoveryAction::Ambiguous {
                op_uuid,
                summary,
                help,
            } => {
                if first_ambiguous.is_none() {
                    first_ambiguous = Some(LoomError::AmbiguousRecovery {
                        op_uuid: op_uuid.clone(),
                        summary: summary.clone(),
                        help: help.clone(),
                    });
                }
            }
        }
    }
    if let Some(err) = first_ambiguous {
        return Err(err);
    }
    Ok(actions)
}

pub fn recover_command(paths: &StorePaths, dry_run: bool) -> Result<Vec<RecoveryAction>> {
    if dry_run {
        // Strictly non-creating inspection: never create store directories, lock files,
        // or SQLite files while previewing recovery state.
        let _lock = paths.try_acquire_shared_existing()?;
        if !paths.journal_dir.exists() {
            return Ok(Vec::new());
        }
        return recover_all_journals_with_catalog(paths, None, true);
    }
    let lock = paths.acquire_exclusive()?;
    recover_all_journals_locked(paths, &lock, false)
}

/// Dismiss a State 4 (Ambiguous) journal after manual user inspection (RFC 0003 §1 & §10):
/// refuses States 1–3, releases locked `reserved` pin, unlinks temporary `.meta` if no active
/// pins remain, and deletes journal.
pub fn ack_manual_recovery(paths: &StorePaths, op_uuid: &str) -> Result<()> {
    validate_op_uuid(op_uuid)?;
    let _lock = paths.acquire_exclusive()?;
    let jpath = journal_file_path(&paths.journal_dir, op_uuid)?;
    if !jpath.exists() {
        return Err(LoomError::NotFound(format!("journal `{op_uuid}`")));
    }

    let mut cat = Catalog::open_writable(&paths.catalog_path)?;

    // RFC 0003 §1: `--ack-manual` MUST refuse journals in States 1–3 (only State 4 allowed!).
    let parsed_journal = read_journal_file(&jpath).ok();
    if let Some(ref j) = parsed_journal
        && j.op_uuid == op_uuid
    {
        let preview = recover_one_journal(paths, None, j, true)?;
        if !matches!(preview, RecoveryAction::Ambiguous { .. }) {
            return Err(LoomError::SyncPrecondition {
                path: jpath,
                reason: format!(
                    "journal `{op_uuid}` is automatically recoverable ({preview:?}), not in State 4 (Ambiguous)"
                ),
                help: Some("Run `loom recover` to complete automatic recovery safely.".to_owned()),
            });
        }
    }

    let parsed_sid = parsed_journal
        .as_ref()
        .and_then(|j| SnapshotId::parse(&j.snapshot_id).ok());

    cat.release_reserved_pin(op_uuid)?;

    if let Some(sid) = parsed_sid {
        let remaining = cat.list_pins_for_snapshot(&sid)?;
        if remaining.is_empty() {
            remove_meta_file(&paths.snapshots_dir, &sid)?;
        }
    }

    remove_journal(&paths.journal_dir, op_uuid)?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotKind {
    Absent,
    Source,
    Stage,
    Other,
}

fn classify_slot(
    path: &Path,
    source_id: &DirIdentity,
    stage_id: Option<&DirIdentity>,
) -> Result<SlotKind> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(SlotKind::Absent),
        Err(e) => Err(LoomError::Io(e)),
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                return Ok(SlotKind::Other);
            }
            let Some(id) = dir_identity_no_follow(path)? else {
                return Ok(SlotKind::Other);
            };
            if &id == source_id {
                Ok(SlotKind::Source)
            } else if stage_id == Some(&id) {
                Ok(SlotKind::Stage)
            } else {
                Ok(SlotKind::Other)
            }
        }
    }
}

fn recover_all_journals_locked(
    paths: &StorePaths,
    _lock: &ExclusiveLock,
    dry_run: bool,
) -> Result<Vec<RecoveryAction>> {
    let mut cat = Catalog::open_writable(&paths.catalog_path)?;
    recover_all_journals_with_catalog(paths, Some(&mut cat), dry_run)
}

fn recover_all_journals_with_catalog(
    paths: &StorePaths,
    mut cat: Option<&mut Catalog>,
    dry_run: bool,
) -> Result<Vec<RecoveryAction>> {
    let journal_files = list_journal_files(&paths.journal_dir)?;
    if journal_files.is_empty() {
        return Ok(Vec::new());
    }

    let mut actions = Vec::new();

    for jpath in journal_files {
        let stem = jpath
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_owned();

        let journal = match read_journal_file(&jpath) {
            Ok(j) => j,
            Err(e) => {
                actions.push(RecoveryAction::Ambiguous {
                    op_uuid: stem.clone(),
                    summary: format!("corrupt or unreadable journal `{}`: {e}", jpath.display()),
                    help: format!(
                        "Inspect directories manually, then run `loom recover --ack-manual {stem}`."
                    ),
                });
                continue;
            }
        };

        // RFC 0003 §10 check #2: `journal.op_uuid` MUST match `<op-uuid>.loom-journal` filename stem.
        if journal.op_uuid != stem {
            actions.push(RecoveryAction::Ambiguous {
                op_uuid: stem.clone(),
                summary: format!(
                    "journal filename stem `{stem}` does not match embedded op_uuid `{}`",
                    journal.op_uuid
                ),
                help: format!(
                    "Inspect `{}` manually, then run `loom recover --ack-manual {stem}`.",
                    jpath.display()
                ),
            });
            continue;
        }

        let action = recover_one_journal(paths, cat.as_deref_mut(), &journal, dry_run)?;
        actions.push(action);
    }

    Ok(actions)
}

fn recover_one_journal(
    paths: &StorePaths,
    cat: Option<&mut Catalog>,
    journal: &SyncJournal,
    dry_run: bool,
) -> Result<RecoveryAction> {
    let make_ambiguous = |reason: String| RecoveryAction::Ambiguous {
        op_uuid: journal.op_uuid.clone(),
        summary: reason,
        help: format!(
            "All directories and snapshot `{}` were preserved untouched. Inspect `{}` (stage `{}`, backup `{}`), recover files if needed via `loom checkout {} <dir>`, then run `loom recover --ack-manual {}`.",
            journal.snapshot_id,
            journal.target_path.display(),
            journal.stage_path().display(),
            journal.backup_path().display(),
            journal.snapshot_id,
            journal.op_uuid
        ),
    };

    // Verify parent directory identity matches recorded `parent_identity`.
    let actual_parent = dir_identity_no_follow(&journal.parent_path)?;
    if actual_parent.as_ref() != Some(&journal.parent_identity) {
        return Ok(make_ambiguous(format!(
            "parent directory `{}` identity changed or is missing",
            journal.parent_path.display()
        )));
    }

    let t_slot = classify_slot(
        &journal.target_path,
        &journal.source_identity,
        journal.stage_identity.as_ref(),
    )?;
    let s_slot = classify_slot(
        &journal.stage_path(),
        &journal.source_identity,
        journal.stage_identity.as_ref(),
    )?;
    let b_slot = classify_slot(
        &journal.backup_path(),
        &journal.source_identity,
        journal.stage_identity.as_ref(),
    )?;

    let is_atomic = journal.swap_strategy == SwapStrategy::AtomicExchange;
    let sid = SnapshotId::parse(&journal.snapshot_id)?;
    let expected_root = TreeDigest::parse_canonical(&journal.root_tree_digest)?;

    // State 3b: Interrupted backup cleanup (`phase == CleaningBackup`).
    // Must still verify slot identities (`T == Stage`, `B ∈ {Source, Absent}`, and `S == Absent`
    // for two_rename); any unexpected identity MUST enter State 4 immediately (never fall through
    // to State 1/2/3a on a partially deleted backup!).
    if journal.phase == JournalPhase::CleaningBackup {
        let state3b = t_slot == SlotKind::Stage
            && if is_atomic {
                matches!(b_slot, SlotKind::Source | SlotKind::Absent)
            } else {
                s_slot == SlotKind::Absent && matches!(b_slot, SlotKind::Source | SlotKind::Absent)
            };
        if !state3b {
            return Ok(make_ambiguous(format!(
                "unexpected directory slot identities during cleaning_backup (target={t_slot:?}, stage={s_slot:?}, backup={b_slot:?})"
            )));
        }
        if !dry_run {
            let cat = cat.expect("writable catalog required for non-dry-run recovery");
            finalize_catalog_idempotent(paths, cat, journal, &sid)?;
            if b_slot == SlotKind::Source {
                fs::remove_dir_all(journal.backup_path())?;
                sync_dir_barrier(&journal.parent_path)?;
            }
            if journal.reserved_tag.is_none() && cat.list_pins_for_snapshot(&sid)?.is_empty() {
                remove_meta_file(&paths.snapshots_dir, &sid)?;
            }
            remove_journal(&paths.journal_dir, &journal.op_uuid)?;
        }
        return Ok(RecoveryAction::ResumedBackupCleanup {
            op_uuid: journal.op_uuid.clone(),
            target: journal.target_path.clone(),
        });
    }

    // Check RFC 0003 §10 State 1 special case: crash between `mkdir(stage_path)` and writing
    // `phase = "staging"` leaves `phase == Preparing`, `stage_identity == None`, and an EMPTY
    // directory at `stage_path`.
    let preparing_empty_stage = journal.phase == JournalPhase::Preparing
        && journal.stage_identity.is_none()
        && s_slot == SlotKind::Other
        && is_empty_real_dir(&journal.stage_path())?;

    // State 1: Original Intact (`T == Source`, no backup moved).
    let stage_ok_for_state1 =
        matches!(s_slot, SlotKind::Stage | SlotKind::Absent) || preparing_empty_stage;
    let state1 = t_slot == SlotKind::Source
        && if is_atomic {
            stage_ok_for_state1
        } else {
            b_slot == SlotKind::Absent && stage_ok_for_state1
        };
    if state1 {
        if !dry_run {
            let cat = cat.expect("writable catalog required for non-dry-run recovery");
            if s_slot == SlotKind::Stage {
                fs::remove_dir_all(journal.stage_path())?;
                sync_dir_barrier(&journal.parent_path)?;
            } else if preparing_empty_stage {
                // Non-recursive `rmdir` so we can never delete unexpected contents.
                fs::remove_dir(journal.stage_path())?;
                sync_dir_barrier(&journal.parent_path)?;
            }
            abort_before_swap(paths, cat, journal)?;
        }
        return Ok(RecoveryAction::AbortedOriginalIntact {
            op_uuid: journal.op_uuid.clone(),
            target: journal.target_path.clone(),
        });
    }

    // State 2: Original Missing, Backup Intact (`two_rename_*` only).
    let state2 = !is_atomic
        && t_slot == SlotKind::Absent
        && b_slot == SlotKind::Source
        && matches!(s_slot, SlotKind::Stage | SlotKind::Absent);
    if state2 {
        if !dry_run {
            let cat = cat.expect("writable catalog required for non-dry-run recovery");
            fs::rename(journal.backup_path(), &journal.target_path)?;
            sync_dir_barrier(&journal.parent_path)?;
            if dir_identity_no_follow(&journal.target_path)? != Some(journal.source_identity.clone())
            {
                return Ok(make_ambiguous(
                    "restored target directory identity did not match recorded source_identity"
                        .to_owned(),
                ));
            }
            if s_slot == SlotKind::Stage {
                fs::remove_dir_all(journal.stage_path())?;
                sync_dir_barrier(&journal.parent_path)?;
            }
            abort_before_swap(paths, cat, journal)?;
        }
        return Ok(RecoveryAction::RestoredBackup {
            op_uuid: journal.op_uuid.clone(),
            target: journal.target_path.clone(),
        });
    }

    // State 3a: Stage Installed (Pre-Cleanup).
    let state3a = t_slot == SlotKind::Stage
        && if is_atomic {
            matches!(b_slot, SlotKind::Source | SlotKind::Absent)
        } else {
            s_slot == SlotKind::Absent && matches!(b_slot, SlotKind::Source | SlotKind::Absent)
        };
    if state3a {
        // Only re-verify `T` against `root_tree_digest` when phase was `Preparing` or `Staging`!
        // Once `phase` reached `Staged` or later, `stage_path` was already verified & fsynced,
        // so post-swap user/Spotlight edits in `T` must NOT trigger a false State 4 (RFC 0003 §10).
        if matches!(journal.phase, JournalPhase::Preparing | JournalPhase::Staging) {
            match compute_tree_digest_readonly(&journal.target_path, true) {
                Ok(actual_t) if actual_t == expected_root => {}
                Ok(actual_t) => {
                    return Ok(make_ambiguous(format!(
                        "installed stage `{}` digest {actual_t} does not match expected {expected_root}",
                        journal.target_path.display()
                    )));
                }
                Err(e) => {
                    return Ok(make_ambiguous(format!(
                        "failed to verify installed stage `{}`: {e}",
                        journal.target_path.display()
                    )));
                }
            }
        }

        // If backup slot holds Source, verify backup is unchanged (honoring `allow_lossy_metadata`)
        // before deleting it; ANY verification error enters State 4 rather than aborting recovery!
        if b_slot == SlotKind::Source
            && let Err(reason) = verify_backup_unchanged(
                &journal.backup_path(),
                expected_root,
                journal.allow_lossy_metadata,
            )
        {
            return Ok(make_ambiguous(format!(
                "backup directory `{}` verification failed: {reason}",
                journal.backup_path().display()
            )));
        }

        if !dry_run {
            let cat = cat.expect("writable catalog required for non-dry-run recovery");
            finalize_catalog_idempotent(paths, cat, journal, &sid)?;
            if b_slot == SlotKind::Source {
                let mut updated = journal.clone();
                updated.phase = JournalPhase::CleaningBackup;
                write_journal_atomic(&paths.tmp_dir, &paths.journal_dir, &updated)?;
                fs::remove_dir_all(journal.backup_path())?;
                sync_dir_barrier(&journal.parent_path)?;
            }
            if journal.reserved_tag.is_none() && cat.list_pins_for_snapshot(&sid)?.is_empty() {
                remove_meta_file(&paths.snapshots_dir, &sid)?;
            }
            remove_journal(&paths.journal_dir, &journal.op_uuid)?;
        }

        return Ok(RecoveryAction::FinalizedInstalledStage {
            op_uuid: journal.op_uuid.clone(),
            target: journal.target_path.clone(),
            snapshot_id: journal.snapshot_id.clone(),
        });
    }

    // State 4: Ambiguous — preserve everything untouched and keep `reserved_tag` locked!
    Ok(make_ambiguous(format!(
        "unexpected directory slot identities (phase={:?}, target={t_slot:?}, stage={s_slot:?}, backup={b_slot:?})",
        journal.phase
    )))
}

fn finalize_catalog_idempotent(
    paths: &StorePaths,
    cat: &mut Catalog,
    journal: &SyncJournal,
    sid: &SnapshotId,
) -> Result<()> {
    if let Some(ref tag) = journal.reserved_tag {
        // Rewrite `.meta` with active pin first, then idempotently promote/insert in SQLite.
        let existing_pins = cat.list_pins_for_snapshot(sid)?;
        let reserved_reason = existing_pins
            .iter()
            .find(|p| p.op_uuid.as_deref() == Some(&journal.op_uuid) || p.name.as_deref() == Some(tag))
            .and_then(|p| p.reason.clone());
        let mut pins: Vec<MetaPin> = existing_pins
            .into_iter()
            .filter(|p| p.op_uuid.as_deref() != Some(&journal.op_uuid) && p.name.as_deref() != Some(tag))
            .map(|p| MetaPin {
                name: p.name,
                state: p.state,
                op_uuid: p.op_uuid,
                pinned_at: p.pinned_at,
                reason: p.reason,
            })
            .collect();
        pins.push(MetaPin {
            name: Some(tag.clone()),
            state: PinState::Active,
            op_uuid: None,
            pinned_at: journal.created_at_unix,
            reason: reserved_reason.clone(),
        });
        let next_gen = current_meta_generation(&paths.snapshots_dir, sid) + 1;
        let export = cat.build_meta_export(sid, next_gen, Some(pins))?;
        write_meta_atomic(&paths.tmp_dir, &paths.snapshots_dir, &export)?;
        cat.ensure_active_pin_for_sync(sid, tag, &journal.op_uuid, reserved_reason.as_deref())?;
    }
    Ok(())
}

fn is_empty_real_dir(path: &Path) -> io::Result<bool> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(false);
    };
    if !meta.file_type().is_dir() {
        return Ok(false);
    }
    Ok(fs::read_dir(path)?.next().is_none())
}

fn verify_backup_unchanged(
    backup_path: &Path,
    expected_root: TreeDigest,
    allow_lossy_metadata: bool,
) -> std::result::Result<(), String> {
    let actual = compute_tree_digest_readonly(backup_path, allow_lossy_metadata)
        .map_err(|e| e.to_string())?;
    if actual != expected_root {
        return Err(format!(
            "digest {actual} does not match expected {expected_root}"
        ));
    }
    Ok(())
}

/// Pure read-only TreeDigest computation (used to verify backup `B` or unverified `T`).
/// When `allow_lossy_metadata` is false, also verifies no Class 2/3 host metadata appeared on `B`.
fn compute_tree_digest_readonly(root: &Path, allow_lossy_metadata: bool) -> Result<TreeDigest> {
    fn walk(
        dir: &Path,
        rel_dir: &mut Vec<String>,
        depth: usize,
        allow_lossy_metadata: bool,
    ) -> Result<TreeDigest> {
        if depth > MAX_TREE_DEPTH {
            return Err(LoomError::Wire("tree depth exceeded".to_owned()));
        }
        let dir_meta = fs::symlink_metadata(dir)?;
        if !allow_lossy_metadata {
            let rel_str = if rel_dir.is_empty() {
                ".".to_owned()
            } else {
                rel_dir.join("/")
            };
            let _ = check_host_metadata(dir, &rel_str, &dir_meta, false)?;
        }
        let mut entries = Vec::new();
        for item in fs::read_dir(dir)? {
            let item = item?;
            let os_name = item.file_name();
            let name = os_name
                .to_str()
                .ok_or_else(|| LoomError::Wire("non-UTF-8 entry name".to_owned()))?
                .to_owned();
            let path = item.path();
            let meta = fs::symlink_metadata(&path)?;
            let mut entry_rel = rel_dir.clone();
            entry_rel.push(name.clone());
            if !allow_lossy_metadata {
                let _ = check_host_metadata(&path, &entry_rel.join("/"), &meta, false)?;
            }
            let ft = meta.file_type();
            let kind = if ft.is_dir() {
                rel_dir.push(name.clone());
                let child = walk(&path, rel_dir, depth + 1, allow_lossy_metadata)?;
                rel_dir.pop();
                TreeEntryKind::Directory { tree_digest: child }
            } else if ft.is_file() {
                let file_digest = if meta.len() == 0 {
                    FileDigest::EMPTY
                } else {
                    crate::ops::hash_file_streaming(&path)?
                };
                TreeEntryKind::File {
                    executable: unix_executable_flag(&meta),
                    size: meta.len(),
                    file_digest,
                }
            } else if ft.is_symlink() {
                let target = fs::read_link(&path)?
                    .to_str()
                    .ok_or_else(|| LoomError::Wire("non-UTF-8 symlink target".to_owned()))?
                    .to_owned();
                TreeEntryKind::Symlink { target }
            } else {
                return Err(LoomError::Wire("unsupported special file".to_owned()));
            };
            entries.push(TreeEntry { name, kind });
        }
        let tree = Tree::new_canonical(entries)?;
        tree.digest()
    }
    walk(root, &mut Vec::new(), 0, allow_lossy_metadata)
}

fn validate_sync_target_root(
    paths: &StorePaths,
    target_dir: &Path,
) -> Result<(PathBuf, String, PathBuf, DirIdentity, DirIdentity)> {
    // 1. Target must exist and be a real directory (not a symlink).
    let meta = fs::symlink_metadata(target_dir).map_err(|e| LoomError::SyncPrecondition {
        path: target_dir.to_path_buf(),
        reason: format!("cannot inspect target directory: {e}"),
        help: None,
    })?;
    if !meta.file_type().is_dir() {
        return Err(LoomError::SyncPrecondition {
            path: target_dir.to_path_buf(),
            reason: "target must be a real directory, not a file or symlink".to_owned(),
            help: None,
        });
    }

    // Resolve parent path & target file name without following a final symlink.
    let abs_input = if target_dir.is_absolute() {
        target_dir.to_path_buf()
    } else {
        std::env::current_dir()?.join(target_dir)
    };
    let Some(target_name_os) = abs_input.file_name() else {
        return Err(LoomError::SyncPrecondition {
            path: target_dir.to_path_buf(),
            reason: "cannot sync filesystem root directory".to_owned(),
            help: None,
        });
    };
    let target_name = target_name_os
        .to_str()
        .ok_or_else(|| LoomError::SyncPrecondition {
            path: target_dir.to_path_buf(),
            reason: "target directory name is not valid UTF-8".to_owned(),
            help: None,
        })?
        .to_owned();
    let Some(raw_parent) = abs_input.parent() else {
        return Err(LoomError::SyncPrecondition {
            path: target_dir.to_path_buf(),
            reason: "target directory has no parent directory".to_owned(),
            help: None,
        });
    };
    let canonical_parent = fs::canonicalize(raw_parent)?;
    let abs_target = canonical_parent.join(&target_name);
    let canonical_target = fs::canonicalize(&abs_target)?;

    // 2. Non-mount point check (`dev(target) == dev(parent)`).
    let parent_id = dir_identity_no_follow(&canonical_parent)?.ok_or_else(|| {
        LoomError::SyncPrecondition {
            path: abs_target.clone(),
            reason: "target parent is not a directory".to_owned(),
            help: None,
        }
    })?;
    let source_id = dir_identity_no_follow(&abs_target)?.ok_or_else(|| {
        LoomError::SyncPrecondition {
            path: abs_target.clone(),
            reason: "target is not a directory".to_owned(),
            help: None,
        }
    })?;
    let _ = meta;
    if parent_id.dev != source_id.dev || parent_id == source_id {
        return Err(LoomError::SyncPrecondition {
            path: abs_target,
            reason: "target directory is a mount point or filesystem root".to_owned(),
            help: None,
        });
    }

    // 3. Reject CWD == target or CWD inside target (RFC 0003 §3, never overridable).
    if let Ok(cwd) = std::env::current_dir().and_then(fs::canonicalize)
        && (cwd == canonical_target || cwd.starts_with(&canonical_target))
    {
        return Err(LoomError::SyncPrecondition {
            path: abs_target,
            reason: "current working directory is inside the target directory".to_owned(),
            help: Some("`cd` outside the directory before running `loom sync`.".to_owned()),
        });
    }

    // 4. Local filesystem check.
    verify_local_filesystem(&abs_target)?;
    verify_local_filesystem(&canonical_parent)?;

    // 5. Disjoint from `~/.loom/store`.
    let canonical_store = fs::canonicalize(&paths.root).unwrap_or_else(|_| paths.root.clone());
    if canonical_target == canonical_store
        || canonical_target.starts_with(&canonical_store)
        || canonical_store.starts_with(&canonical_target)
    {
        return Err(LoomError::SyncPrecondition {
            path: abs_target,
            reason: format!(
                "target overlaps with Loom store `{}`",
                canonical_store.display()
            ),
            help: None,
        });
    }

    Ok((
        canonical_parent,
        target_name,
        abs_target,
        parent_id,
        source_id,
    ))
}

type CapturedMap = BTreeMap<Vec<String>, CapturedEntry>;

fn walk_validate_and_chunk_for_sync(
    root: &Path,
    expected_dev: u64,
    allow_lossy: bool,
    blob_store: &LooseBlobStore,
) -> Result<(BuiltIngest, CapturedMap, Vec<DroppedMetadata>)> {
    let mut captured: BTreeMap<Vec<String>, CapturedEntry> = BTreeMap::new();
    let mut dropped_all: Vec<DroppedMetadata> = Vec::new();
    let mut trees_by_digest: BTreeMap<TreeDigest, (Tree, Vec<u8>)> = BTreeMap::new();
    let mut maps_by_digest: BTreeMap<MapDigest, (ChunkMap, Vec<u8>)> = BTreeMap::new();
    let mut snapshot_maps_dedup: BTreeMap<FileDigest, MapDigest> = BTreeMap::new();
    let mut files_count: u64 = 0;
    let mut dirs_count: u64 = 0;
    let mut symlinks_count: u64 = 0;
    let mut logical_bytes: u64 = 0;
    let mut new_chunk_bytes: u64 = 0;
    let mut reused_chunk_bytes: u64 = 0;

    #[allow(clippy::too_many_arguments)]
    fn visit(
        abs_dir: &Path,
        rel_dir: &mut Vec<String>,
        depth: usize,
        expected_dev: u64,
        allow_lossy: bool,
        blob_store: &LooseBlobStore,
        captured: &mut BTreeMap<Vec<String>, CapturedEntry>,
        dropped_all: &mut Vec<DroppedMetadata>,
        trees_by_digest: &mut BTreeMap<TreeDigest, (Tree, Vec<u8>)>,
        maps_by_digest: &mut BTreeMap<MapDigest, (ChunkMap, Vec<u8>)>,
        snapshot_maps_dedup: &mut BTreeMap<FileDigest, MapDigest>,
        files_count: &mut u64,
        dirs_count: &mut u64,
        symlinks_count: &mut u64,
        logical_bytes: &mut u64,
        new_chunk_bytes: &mut u64,
        reused_chunk_bytes: &mut u64,
    ) -> Result<TreeDigest> {
        if depth > MAX_TREE_DEPTH {
            return Err(LoomError::Wire(format!(
                "directory nesting exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
            )));
        }
        *dirs_count += 1;

        let dir_meta = fs::symlink_metadata(abs_dir)?;
        let dir_id = file_identity_no_follow(abs_dir, &dir_meta)?;
        if dir_id.dev != expected_dev {
            return Err(LoomError::SyncPrecondition {
                path: abs_dir.to_path_buf(),
                reason: "nested mount point encountered inside target directory".to_owned(),
                help: None,
            });
        }
        check_structural_mode_and_flags(abs_dir, &dir_meta)?;
        let rel_str = if rel_dir.is_empty() {
            ".".to_owned()
        } else {
            rel_dir.join("/")
        };
        dropped_all.extend(check_host_metadata(abs_dir, &rel_str, &dir_meta, allow_lossy)?);

        if !rel_dir.is_empty() {
            captured.insert(
                rel_dir.clone(),
                CapturedEntry {
                    kind: CapturedKind::Directory,
                    identity: dir_id,
                },
            );
        }

        let mut raw_entries = Vec::new();
        for item in fs::read_dir(abs_dir)? {
            let item = item?;
            let os_name = item.file_name();
            let name = os_name
                .to_str()
                .ok_or_else(|| LoomError::SyncPrecondition {
                    path: item.path(),
                    reason: "entry name is not valid UTF-8".to_owned(),
                    help: None,
                })?
                .to_owned();
            validate_tier_a_name(&name)?;
            raw_entries.push((name, item.path()));
        }
        raw_entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

        let mut tree_entries = Vec::with_capacity(raw_entries.len());
        for (name, path) in raw_entries {
            let pre_meta = fs::symlink_metadata(&path)?;
            let pre_id = file_identity_no_follow(&path, &pre_meta)?;
            if pre_id.dev != expected_dev {
                return Err(LoomError::SyncPrecondition {
                    path,
                    reason: "nested mount point encountered inside target directory".to_owned(),
                    help: None,
                });
            }
            check_structural_mode_and_flags(&path, &pre_meta)?;

            let mut entry_rel = rel_dir.clone();
            entry_rel.push(name.clone());
            let entry_rel_str = entry_rel.join("/");

            let ft = pre_meta.file_type();
            if ft.is_dir() {
                rel_dir.push(name.clone());
                let child_dig = visit(
                    &path,
                    rel_dir,
                    depth + 1,
                    expected_dev,
                    allow_lossy,
                    blob_store,
                    captured,
                    dropped_all,
                    trees_by_digest,
                    maps_by_digest,
                    snapshot_maps_dedup,
                    files_count,
                    dirs_count,
                    symlinks_count,
                    logical_bytes,
                    new_chunk_bytes,
                    reused_chunk_bytes,
                )?;
                rel_dir.pop();
                tree_entries.push(TreeEntry {
                    name,
                    kind: TreeEntryKind::Directory {
                        tree_digest: child_dig,
                    },
                });
            } else if ft.is_file() {
                if pre_id.nlink > 1 {
                    return Err(LoomError::SyncPrecondition {
                        path,
                        reason: format!(
                            "hardlinked regular file (nlink = {}) cannot be safely round-tripped",
                            pre_id.nlink
                        ),
                        help: None,
                    });
                }
                dropped_all.extend(check_host_metadata(
                    &path,
                    &entry_rel_str,
                    &pre_meta,
                    allow_lossy,
                )?);

                // Stage 1 & Stage 2 quiescence: open O_NOFOLLOW, stat handle before & after read!
                let file = open_file_no_follow(&path)?;
                let fd_pre_meta = file.metadata()?;
                let fd_pre_id = file_identity_from_handle(&file, &fd_pre_meta)?;
                if fd_pre_id.dev != pre_id.dev
                    || fd_pre_id.ino_hi != pre_id.ino_hi
                    || fd_pre_id.ino_lo != pre_id.ino_lo
                {
                    return Err(LoomError::QuiescenceViolation {
                        path,
                        detail: "file replaced between readdir and open".to_owned(),
                    });
                }

                let chunked = chunk_and_store_file(&file, fd_pre_id.size, blob_store).map_err(|e| {
                    if matches!(e, LoomError::Wire(ref msg) if msg.contains("size changed") || msg.contains("grew")) {
                        LoomError::QuiescenceViolation {
                            path: path.clone(),
                            detail: e.to_string(),
                        }
                    } else {
                        e
                    }
                })?;

                let fd_post_meta = file.metadata()?;
                let fd_post_id = file_identity_from_handle(&file, &fd_post_meta)?;
                let path_post_meta = fs::symlink_metadata(&path)?;
                let path_post_id = file_identity_no_follow(&path, &path_post_meta)?;
                if fd_post_id != fd_pre_id
                    || path_post_id.dev != fd_pre_id.dev
                    || path_post_id.ino_hi != fd_pre_id.ino_hi
                    || path_post_id.ino_lo != fd_pre_id.ino_lo
                {
                    return Err(LoomError::QuiescenceViolation {
                        path,
                        detail: "file metadata changed while reading".to_owned(),
                    });
                }

                let executable = unix_executable_flag(&pre_meta);
                *files_count += 1;
                *logical_bytes = logical_bytes.saturating_add(chunked.size);
                *new_chunk_bytes = new_chunk_bytes.saturating_add(chunked.new_chunk_bytes);
                *reused_chunk_bytes = reused_chunk_bytes.saturating_add(chunked.reused_chunk_bytes);
                if let Some(cmap) = chunked.chunk_map {
                    let (md, bytes) = cmap.encode_with_digest()?;
                    maps_by_digest.entry(md).or_insert((cmap, bytes));
                    snapshot_maps_dedup.entry(chunked.file_digest).or_insert(md);
                }

                captured.insert(
                    entry_rel,
                    CapturedEntry {
                        kind: CapturedKind::File { executable },
                        identity: fd_pre_id,
                    },
                );
                tree_entries.push(TreeEntry {
                    name,
                    kind: TreeEntryKind::File {
                        executable,
                        size: chunked.size,
                        file_digest: chunked.file_digest,
                    },
                });
            } else if ft.is_symlink() {
                dropped_all.extend(check_host_metadata(
                    &path,
                    &entry_rel_str,
                    &pre_meta,
                    allow_lossy,
                )?);
                let target = fs::read_link(&path)?
                    .to_str()
                    .ok_or_else(|| LoomError::SyncPrecondition {
                        path: path.clone(),
                        reason: "symlink target is not valid UTF-8".to_owned(),
                        help: None,
                    })?
                    .to_owned();
                validate_wire_symlink_target(&target)?;
                *symlinks_count += 1;
                captured.insert(
                    entry_rel,
                    CapturedEntry {
                        kind: CapturedKind::Symlink {
                            target: target.clone(),
                        },
                        identity: pre_id,
                    },
                );
                tree_entries.push(TreeEntry {
                    name,
                    kind: TreeEntryKind::Symlink { target },
                });
            } else {
                return Err(LoomError::SyncPrecondition {
                    path,
                    reason: "unsupported special file kind (FIFO, socket, or device)".to_owned(),
                    help: None,
                });
            }
        }

        let tree = Tree::new_canonical(tree_entries)?;
        let (td, bytes) = tree.encode_with_digest()?;
        trees_by_digest.entry(td).or_insert((tree, bytes));
        Ok(td)
    }

    let root_tree_digest = visit(
        root,
        &mut Vec::new(),
        0,
        expected_dev,
        allow_lossy,
        blob_store,
        &mut captured,
        &mut dropped_all,
        &mut trees_by_digest,
        &mut maps_by_digest,
        &mut snapshot_maps_dedup,
        &mut files_count,
        &mut dirs_count,
        &mut symlinks_count,
        &mut logical_bytes,
        &mut new_chunk_bytes,
        &mut reused_chunk_bytes,
    )?;

    validate_tree_symlinks(root_tree_digest, |td| {
        trees_by_digest
            .get(&td)
            .map(|(t, _)| t.clone())
            .ok_or_else(|| LoomError::NotFound(td.to_canonical()))
    })?;

    let built = BuiltIngest {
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
        files: files_count,
        directories: dirs_count,
        symlinks: symlinks_count,
        logical_bytes,
        new_chunk_bytes,
        reused_chunk_bytes,
    };
    Ok((built, captured, dropped_all))
}

fn verify_quiescence(
    root: &Path,
    expected_dev: u64,
    expected: &BTreeMap<Vec<String>, CapturedEntry>,
) -> std::result::Result<(), String> {
    let mut actual: BTreeMap<Vec<String>, CapturedEntry> = BTreeMap::new();

    fn rescan(
        dir: &Path,
        rel_dir: &mut Vec<String>,
        expected_dev: u64,
        out: &mut BTreeMap<Vec<String>, CapturedEntry>,
    ) -> std::result::Result<(), String> {
        let rd = fs::read_dir(dir).map_err(|e| format!("read_dir `{}`: {e}", dir.display()))?;
        for item in rd {
            let item = item.map_err(|e| format!("dir entry: {e}"))?;
            let os_name = item.file_name();
            let name = os_name
                .to_str()
                .ok_or_else(|| "non-UTF-8 entry appeared during sync".to_owned())?
                .to_owned();
            let path = item.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| format!("stat `{}`: {e}", path.display()))?;
            let id = file_identity_no_follow(&path, &meta)
                .map_err(|e| format!("file_id `{}`: {e}", path.display()))?;
            if id.dev != expected_dev {
                return Err(format!("mount appeared at `{}`", path.display()));
            }
            let mut entry_rel = rel_dir.clone();
            entry_rel.push(name.clone());
            let ft = meta.file_type();
            if ft.is_dir() {
                out.insert(
                    entry_rel.clone(),
                    CapturedEntry {
                        kind: CapturedKind::Directory,
                        identity: id,
                    },
                );
                rel_dir.push(name);
                rescan(&path, rel_dir, expected_dev, out)?;
                rel_dir.pop();
            } else if ft.is_file() {
                out.insert(
                    entry_rel,
                    CapturedEntry {
                        kind: CapturedKind::File {
                            executable: unix_executable_flag(&meta),
                        },
                        identity: id,
                    },
                );
            } else if ft.is_symlink() {
                let target = fs::read_link(&path)
                    .map_err(|e| format!("read_link: {e}"))?
                    .to_str()
                    .ok_or_else(|| "non-UTF-8 symlink target".to_owned())?
                    .to_owned();
                out.insert(
                    entry_rel,
                    CapturedEntry {
                        kind: CapturedKind::Symlink { target },
                        identity: id,
                    },
                );
            } else {
                return Err(format!("special file appeared at `{}`", path.display()));
            }
        }
        Ok(())
    }

    rescan(root, &mut Vec::new(), expected_dev, &mut actual)?;

    if actual.len() != expected.len() {
        return Err(format!(
            "entry count changed (was {}, now {})",
            expected.len(),
            actual.len()
        ));
    }
    for (path, exp) in expected {
        match actual.get(path) {
            None => return Err(format!("entry `{}` was removed", path.join("/"))),
            Some(act) if act != exp => {
                return Err(format!("entry `{}` changed during sync", path.join("/")));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

fn sync_tree_recursive(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_dir() {
            sync_tree_recursive(&path)?;
        } else if meta.file_type().is_file() {
            // On Windows, `FlushFileBuffers` (`File::sync_all`) requires `GENERIC_WRITE`
            // and returns `ERROR_ACCESS_DENIED` (os error 5) on read-only handles.
            #[cfg(windows)]
            let f = fs::OpenOptions::new().write(true).open(&path)?;
            #[cfg(not(windows))]
            let f = open_file_no_follow(&path)?;
            sync_file_regular(&f)?;
        }
    }
    sync_dir_regular(dir)
}
