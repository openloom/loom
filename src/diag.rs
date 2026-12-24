use std::cell::RefCell;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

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
    /// A read-only store had pending sync journals that could not be recovered
    /// automatically during startup.
    ReadOnlyStoreSkippedRecovery,
    /// Automatic startup recovery resolved an interrupted `loom sync` journal.
    StartupRecoveryApplied {
        op_uuid: String,
        target: PathBuf,
        summary: String,
    },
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
