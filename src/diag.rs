use std::cell::RefCell;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Serialize, Serializer};

use crate::fs_meta::MetadataClass;

/// Structured, non-fatal operational warning emitted by Loom library operations.
///
/// Library callers receive warnings through [`with_warning_sink`] without any
/// unsolicited writes to `stderr`; the CLI installs a `stderr` handler via
/// [`install_default_warning_handler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoomWarning {
    /// `--allow-lossy-metadata` dropped a non-canonical host metadata attribute
    /// before staging a `loom sync` replacement.
    DroppedSyncMetadata {
        class: MetadataClass,
        rel_path: String,
        detail: String,
    },
    /// A `loom.lock` recorded in `lockfile_roots` could not be read (for example
    /// because its volume is disconnected or permissions changed); its artifacts
    /// are retained until Loom can check it again.
    UnreadableLockfile {
        path: PathBuf,
        reason: String,
    },
    /// A `loom.lock` exists on disk but could not be parsed as a supported
    /// schema version; its artifacts are retained conservatively.
    CorruptLockfile {
        path: PathBuf,
        reason: String,
    },
    /// A `.loom-journal` file in `journal/` could not be read or verified.
    UnreadableJournal {
        path: PathBuf,
        reason: String,
    },
    /// `catalog.sqlite` is missing or uninitialized while inspecting on-disk journals.
    IncompleteCatalog {
        path: PathBuf,
        reason: String,
    },
    /// A read-only store had pending sync journals that could not be recovered
    /// automatically during startup.
    ReadOnlyStoreSkippedRecovery,
    /// Automatic startup recovery resolved an interrupted `loom sync` journal.
    StartupRecoveryApplied {
        op_uuid: String,
        target: PathBuf,
        summary: String,
    },
    /// `loom diff` compared two trees whose files were chunked under distinct
    /// chunking profiles, reducing physical chunk reuse.
    MixedChunkProfiles {
        left_profiles: Vec<u32>,
        right_profiles: Vec<u32>,
    },
    /// `loom inspect` detected a mismatch between a cached tree's computed
    /// `PortabilityFacts` and the facts recorded in `loom.lock`.
    PortabilityFactsMismatch {
        artifact: String,
        detail: String,
    },
    /// `loom config check` found a local `source = { path = "..." }` file that
    /// is not currently present on disk.
    MissingLocalSource {
        artifact: String,
        path: PathBuf,
    },
}

/// Stable JSON representation of [`LoomWarning`] (`schema_version = 1`, RFC 0005 §3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SerializedWarning {
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub op_uuid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
}

impl LoomWarning {
    /// Stable `loom::warning::*` diagnostic code for this warning.
    pub fn code(&self) -> &'static str {
        match self {
            LoomWarning::DroppedSyncMetadata { .. } => "loom::warning::dropped_sync_metadata",
            LoomWarning::UnreadableLockfile { .. } => "loom::warning::unreadable_lockfile",
            LoomWarning::CorruptLockfile { .. } => "loom::warning::corrupt_lockfile",
            LoomWarning::UnreadableJournal { .. } => "loom::warning::unreadable_journal",
            LoomWarning::IncompleteCatalog { .. } => "loom::warning::incomplete_catalog",
            LoomWarning::ReadOnlyStoreSkippedRecovery => {
                "loom::warning::readonly_store_skipped_recovery"
            }
            LoomWarning::StartupRecoveryApplied { .. } => "loom::warning::startup_recovery_applied",
            LoomWarning::MixedChunkProfiles { .. } => "loom::warning::mixed_chunk_profiles",
            LoomWarning::PortabilityFactsMismatch { .. } => {
                "loom::warning::portability_facts_mismatch"
            }
            LoomWarning::MissingLocalSource { .. } => "loom::warning::missing_local_source",
        }
    }

    /// Plain-language message without the leading `loom: warning: ` CLI prefix.
    pub fn plain_message(&self) -> String {
        match self {
            LoomWarning::DroppedSyncMetadata {
                class,
                rel_path,
                detail,
            } => {
                let kind = match class {
                    MetadataClass::Security => "security",
                    MetadataClass::AppOrDesktop => "application/desktop",
                };
                format!("dropping {kind} metadata on `{rel_path}`: {detail}")
            }
            LoomWarning::UnreadableLockfile { path, reason } => format!(
                "could not read lockfile `{}` ({reason}); keeping its artifacts until Loom can check it",
                path.display()
            ),
            LoomWarning::CorruptLockfile { path, reason } => format!(
                "could not parse lockfile `{}` ({reason}); keeping its artifacts conservatively",
                path.display()
            ),
            LoomWarning::UnreadableJournal { path, reason } => format!(
                "could not read sync journal `{}` ({reason}); cleanup is blocked until resolved",
                path.display()
            ),
            LoomWarning::IncompleteCatalog { path, reason } => format!(
                "catalog `{}` is incomplete ({reason}); run `loom catalog rebuild` before applying recovery",
                path.display()
            ),
            LoomWarning::ReadOnlyStoreSkippedRecovery => {
                "store is read-only; skipping automatic recovery for pending sync journal(s)"
                    .to_owned()
            }
            LoomWarning::StartupRecoveryApplied {
                op_uuid,
                target,
                summary,
            } => format!("{summary} (sync {op_uuid} for `{}`)", target.display()),
            LoomWarning::MixedChunkProfiles {
                left_profiles,
                right_profiles,
            } => format!(
                "comparing trees with different chunking profiles (left={left_profiles:?}, right={right_profiles:?}); physical chunk reuse is reduced across distinct profiles"
            ),
            LoomWarning::PortabilityFactsMismatch { artifact, detail } => format!(
                "cached tree portability facts for `{artifact}` differ from `loom.lock`: {detail}"
            ),
            LoomWarning::MissingLocalSource { artifact, path } => format!(
                "local source file `{}` for artifact `{artifact}` does not currently exist on disk",
                path.display()
            ),
        }
    }

    pub fn to_serialized(&self) -> SerializedWarning {
        let mut sw = SerializedWarning {
            code: self.code(),
            message: self.plain_message(),
            class: None,
            rel_path: None,
            detail: None,
            path: None,
            reason: None,
            op_uuid: None,
            target: None,
            summary: None,
            artifact: None,
        };
        match self {
            LoomWarning::DroppedSyncMetadata {
                class,
                rel_path,
                detail,
            } => {
                sw.class = Some(match class {
                    MetadataClass::Security => "security",
                    MetadataClass::AppOrDesktop => "app_or_desktop",
                });
                sw.rel_path = Some(rel_path.clone());
                sw.detail = Some(detail.clone());
            }
            LoomWarning::UnreadableLockfile { path, reason }
            | LoomWarning::CorruptLockfile { path, reason }
            | LoomWarning::UnreadableJournal { path, reason }
            | LoomWarning::IncompleteCatalog { path, reason } => {
                sw.path = Some(path.to_string_lossy().into_owned());
                sw.reason = Some(reason.clone());
            }
            LoomWarning::ReadOnlyStoreSkippedRecovery => {}
            LoomWarning::StartupRecoveryApplied {
                op_uuid,
                target,
                summary,
            } => {
                sw.op_uuid = Some(op_uuid.clone());
                sw.target = Some(target.to_string_lossy().into_owned());
                sw.summary = Some(summary.clone());
            }
            LoomWarning::MixedChunkProfiles { .. } => {}
            LoomWarning::PortabilityFactsMismatch { artifact, detail } => {
                sw.artifact = Some(artifact.clone());
                sw.detail = Some(detail.clone());
            }
            LoomWarning::MissingLocalSource { artifact, path } => {
                sw.artifact = Some(artifact.clone());
                sw.path = Some(path.to_string_lossy().into_owned());
            }
        }
        sw
    }

    fn sort_key(&self) -> (&'static str, String, String, String) {
        let sw = self.to_serialized();
        (
            sw.code,
            sw.path
                .or(sw.target)
                .or(sw.rel_path)
                .or(sw.artifact)
                .unwrap_or_default(),
            sw.op_uuid.unwrap_or_default(),
            sw.message,
        )
    }
}

impl Serialize for LoomWarning {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_serialized().serialize(serializer)
    }
}

/// Thread-safe warning collector passed explicitly into inspection functions so
/// parallel (`rayon`) worker threads record deterministically into the same report.
#[derive(Debug, Default)]
pub struct WarningCollector {
    warnings: Mutex<Vec<LoomWarning>>,
}

impl WarningCollector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, warning: LoomWarning) {
        self.warnings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(warning);
    }

    pub fn extend<I: IntoIterator<Item = LoomWarning>>(&self, iter: I) {
        self.warnings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend(iter);
    }

    /// Snapshot warnings in deterministic order without draining (deduplicating identical events).
    pub fn snapshot_sorted(&self) -> Vec<LoomWarning> {
        let mut out = self
            .warnings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        out.sort_by_key(LoomWarning::sort_key);
        out.dedup();
        out
    }

    /// Drain and return deterministically sorted, deduplicated warnings.
    pub fn drain_sorted(&self) -> Vec<LoomWarning> {
        let mut guard = self
            .warnings
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut out = std::mem::take(&mut *guard);
        out.sort_by_key(LoomWarning::sort_key);
        out.dedup();
        out
    }

    /// Consume the collector and return deterministically sorted, deduplicated warnings.
    pub fn into_sorted_vec(self) -> Vec<LoomWarning> {
        let mut out = self
            .warnings
            .into_inner()
            .unwrap_or_else(|p| p.into_inner());
        out.sort_by_key(LoomWarning::sort_key);
        out.dedup();
        out
    }
}

/// Shared return wrapper for library inspection functions: pairs the typed report
/// payload with the exact warnings observed while building it (RFC 0005 §3).
#[derive(Debug, Clone, Serialize)]
pub struct InspectionOutcome<T> {
    pub data: T,
    pub warnings: Vec<LoomWarning>,
}

impl<T> InspectionOutcome<T> {
    pub fn new(data: T, warnings: Vec<LoomWarning>) -> Self {
        Self { data, warnings }
    }
}

impl fmt::Display for LoomWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoomWarning::DroppedSyncMetadata {
                class,
                rel_path,
                detail,
            } => {
                let kind = match class {
                    MetadataClass::Security => "security",
                    MetadataClass::AppOrDesktop => "application/desktop",
                };
                write!(
                    f,
                    "loom sync: dropping {kind} metadata on `{rel_path}`: {detail}"
                )
            }
            LoomWarning::UnreadableLockfile { path, reason } => write!(
                f,
                "loom: warning: could not read lockfile `{}` ({reason}); keeping its artifacts until Loom can check it",
                path.display()
            ),
            LoomWarning::CorruptLockfile { path, reason } => write!(
                f,
                "loom: warning: could not parse lockfile `{}` ({reason}); keeping its artifacts conservatively",
                path.display()
            ),
            LoomWarning::UnreadableJournal { path, reason } => write!(
                f,
                "loom: warning: could not read sync journal `{}` ({reason}); cleanup is blocked until resolved",
                path.display()
            ),
            LoomWarning::IncompleteCatalog { path, reason } => write!(
                f,
                "loom: warning: catalog `{}` is incomplete ({reason}); run `loom catalog rebuild` before applying recovery",
                path.display()
            ),
            LoomWarning::ReadOnlyStoreSkippedRecovery => write!(
                f,
                "loom: warning: store is read-only; skipping automatic recovery for pending sync journal(s)"
            ),
            LoomWarning::StartupRecoveryApplied {
                op_uuid,
                target,
                summary,
            } => write!(
                f,
                "loom recover: {summary} (sync {op_uuid} for `{}`)",
                target.display()
            ),
            LoomWarning::MixedChunkProfiles { .. }
            | LoomWarning::PortabilityFactsMismatch { .. }
            | LoomWarning::MissingLocalSource { .. } => {
                write!(f, "loom: warning: {}", self.plain_message())
            }
        }
    }
}

pub type WarningHandler = Arc<dyn Fn(&LoomWarning) + Send + Sync>;

static DEFAULT_WARNING_HANDLER: OnceLock<WarningHandler> = OnceLock::new();

thread_local! {
    static SCOPED_WARNING_SINK: RefCell<Option<WarningHandler>> = const { RefCell::new(None) };
}

/// Install a process-wide fallback warning handler (called once by the `loom` CLI).
pub fn install_default_warning_handler(handler: WarningHandler) {
    let _ = DEFAULT_WARNING_HANDLER.set(handler);
}

/// Run `f` while routing all emitted [`LoomWarning`] events on this thread to `sink`
/// instead of the process default handler.
pub fn with_warning_sink<T>(sink: WarningHandler, f: impl FnOnce() -> T) -> T {
    struct ResetGuard(Option<WarningHandler>);
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            SCOPED_WARNING_SINK.with(|slot| {
                *slot.borrow_mut() = self.0.take();
            });
        }
    }

    let prev = SCOPED_WARNING_SINK.with(|slot| slot.borrow_mut().replace(sink));
    let _guard = ResetGuard(prev);
    f()
}

/// Emit a structured warning to the active scoped sink (if any) or the installed
/// process default handler. Silent no-op when no handler is installed.
pub fn emit_warning(warning: LoomWarning) {
    let scoped = SCOPED_WARNING_SINK.with(|slot| slot.borrow().clone());
    if let Some(sink) = scoped {
        sink(&warning);
        return;
    }
    if let Some(default_sink) = DEFAULT_WARNING_HANDLER.get() {
        default_sink(&warning);
    }
}
