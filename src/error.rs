use std::path::PathBuf;

use miette::Diagnostic;
use serde::Serialize;
use thiserror::Error;

/// Coarse error category aligned with Loom's four-value CLI exit-code table (RFC 0005 §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCategory {
    General,
    Io,
    PolicyRefusal,
    Integrity,
    Compatibility,
    AmbiguousRecovery,
}

/// Structured error payload serialized inside `--json` envelopes (`schema_version = 1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorDetail {
    /// Stable diagnostic code matching `LoomError`'s `miette::Diagnostic` code.
    pub code: String,
    /// Coarse category aligned with CLI exit codes.
    pub category: ErrorCategory,
    /// Human-readable error message (`Display` of `LoomError`).
    pub message: String,
    /// Optional actionable next step (`Diagnostic::help`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    /// Affected local path, if applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Affected artifact or pin name, if applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    /// Affected sync operation UUID, if applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub op_uuid: Option<String>,
    /// Store open state when the error originated while opening the store.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store_state: Option<String>,
}

#[derive(Debug, Error, miette::Diagnostic)]
pub enum LoomError {
    #[error("wire format error: {0}")]
    #[diagnostic(code(loom::wire::invalid))]
    Wire(String),

    #[error("invalid identifier `{value}`: {reason}")]
    #[diagnostic(code(loom::reference::invalid_identifier))]
    InvalidIdentifier { value: String, reason: String },

    #[error("invalid reference `{input}`: {reason}")]
    #[diagnostic(
        code(loom::reference::invalid),
        help("Use `<name>`, `pin:<name>`, `lock:<name>`, `snap_<ULID>`, or `blake3:<hex>` (optionally followed by `:<subpath>`).")
    )]
    InvalidRef { input: String, reason: String },

    #[error("ambiguous reference `{name}` matches both a local pin and a project lockfile artifact")]
    #[diagnostic(
        code(loom::reference::ambiguous),
        help("Disambiguate using `pin:{name}` or `lock:{name}`, or pass `--manifest <path>`.")
    )]
    AmbiguousRef { name: String },

    #[error("artifact not found: {0}")]
    #[diagnostic(
        code(loom::store::not_found),
        help("Run `loom status` to see locally available pins, workspaces, and cached snapshots.")
    )]
    NotFound(String),

    #[error("locked artifact `{artifact}` is not cached in the local store")]
    #[diagnostic(
        code(loom::store::not_cached),
        help("Run `loom fetch --artifact {artifact}` to populate the local store.")
    )]
    NotCached { artifact: String },

    #[error("chunk not found: {0}")]
    #[diagnostic(
        code(loom::blob::not_found),
        help("Run `loom verify` to check store integrity, or re-fetch from `loom.lock` with `loom fetch`.")
    )]
    BlobNotFound(String),

    #[error("integrity check failed for {kind}: expected {expected}, got {actual}")]
    #[diagnostic(
        code(loom::integrity::digest_mismatch),
        help("Run `loom verify` to inspect store integrity.")
    )]
    DigestMismatch {
        kind: &'static str,
        expected: String,
        actual: String,
    },

    #[error("symlink escape or cycle detected at `{path}`: {reason}")]
    #[diagnostic(
        code(loom::tree::symlink_invalid),
        help("Symlinks stored in Loom must stay within the artifact root without cycles.")
    )]
    SymlinkInvalid { path: String, reason: String },

    #[error("target path projection error for `{path}`: {reason}")]
    #[diagnostic(
        code(loom::checkout::projection),
        help("Check whether the target filesystem supports the names, case distinctions, or symlinks in this artifact.")
    )]
    Projection { path: String, reason: String },

    #[error("cannot check out bare symlink `{path}` without an enclosing directory root")]
    #[diagnostic(
        code(loom::checkout::bare_symlink),
        help("Check out the enclosing directory instead of addressing the symlink directly.")
    )]
    BareSymlinkCheckout { path: String },

    #[error("target `{path}` already exists and is not an empty directory")]
    #[diagnostic(
        code(loom::checkout::target_exists),
        help("Choose a new target path or empty the target directory first.")
    )]
    TargetExists { path: PathBuf },

    #[error("store catalog database error: {0}")]
    #[diagnostic(code(loom::catalog::db))]
    Catalog(String),

    #[error("store catalog integrity error: {0}")]
    #[diagnostic(
        code(loom::integrity::catalog_index),
        help("Run `loom catalog rebuild` to reconstruct `catalog.sqlite` from `snapshots/*.meta` and `journal/*.loom-journal`.")
    )]
    CatalogIntegrity(String),

    #[error("store at `{root}` is incomplete: {reason}")]
    #[diagnostic(
        code(loom::store::incomplete),
        help("Run `loom catalog rebuild` to reconstruct `catalog.sqlite` from `snapshots/*.meta` and `journal/*.loom-journal`.")
    )]
    StoreIncomplete { root: PathBuf, reason: String },

    #[error("store catalog schema version {found} is newer than version {supported} supported by loom {binary_version}{}", binary_path.as_ref().map(|p| format!(" (`{}`)", p.display())).unwrap_or_default())]
    #[diagnostic(
        code(loom::store::schema_too_new),
        help("Upgrade `loom` to a newer version that supports this store schema.")
    )]
    StoreSchemaTooNew {
        found: i32,
        supported: i32,
        binary_version: String,
        binary_path: Option<PathBuf>,
    },

    #[error("catalog `{catalog_path}` is on a read-only mount with an uncheckpointed WAL file (`{wal_path}`, {wal_bytes} bytes)")]
    #[diagnostic(
        code(loom::store::readonly_wal),
        help("Checkpoint the store on a writable mount before reading it from a read-only mount.")
    )]
    StoreReadOnlyWal {
        catalog_path: PathBuf,
        wal_path: PathBuf,
        wal_bytes: u64,
    },

    #[error("`--json` is not supported for `loom {command}` in schema_version 1")]
    #[diagnostic(
        code(loom::cli::json_unsupported),
        help("`--json` is supported for `status` (`cache`), `inspect`, `ls`, `diff`, `config check`, `config schema`, `verify`, `gc`, `recover`, and `unpin`.")
    )]
    JsonUnsupported { command: String },

    #[error("unindexed snapshot metadata file found on disk: `{path}`")]
    #[diagnostic(
        code(loom::catalog::unindexed_meta),
        help("Run `loom catalog rebuild` to reconstruct `catalog.sqlite` from `snapshots/*.meta` and `journal/*.loom-journal`.")
    )]
    UnindexedMeta { path: PathBuf },

    #[error("pin `{name}` already exists (or is reserved by an active/ambiguous sync)")]
    #[diagnostic(
        code(loom::pin::already_exists),
        help("Choose a different pin name, unpin the existing pin with `loom unpin {name}`, or resolve any pending sync via `loom recover`.")
    )]
    PinAlreadyExists { name: String },

    #[error("sync precondition failed for `{path}`: {reason}")]
    #[diagnostic(code(loom::sync::precondition))]
    SyncPrecondition {
        path: PathBuf,
        reason: String,
        #[help]
        help: Option<String>,
    },

    #[error("sync aborted: directory `{path}` was modified while syncing ({detail})")]
    #[diagnostic(
        code(loom::sync::quiescence_violation),
        help("Ensure no compilers, editors, or background tasks are modifying `{}` and retry. Your directory was left untouched.", path.display())
    )]
    QuiescenceViolation { path: PathBuf, detail: String },

    #[error("diff aborted: directory `{path}` changed while reading ({detail})")]
    #[diagnostic(
        code(loom::diff::quiescence_violation),
        help("Ensure no processes are mutating `{}` and retry `loom diff`.", path.display())
    )]
    DiffQuiescenceViolation { path: PathBuf, detail: String },

    #[error("insufficient free space on volume containing `{path}`: need at least {required_bytes} bytes, only {available_bytes} bytes available")]
    #[diagnostic(
        code(loom::sync::insufficient_space),
        help("Free disk space on the target volume before running `loom sync`.")
    )]
    InsufficientSpace {
        path: PathBuf,
        required_bytes: u64,
        available_bytes: u64,
    },

    #[error("ambiguous sync recovery state for operation `{op_uuid}`: {summary}")]
    #[diagnostic(code(loom::sync::ambiguous_recovery))]
    AmbiguousRecovery {
        op_uuid: String,
        summary: String,
        #[help]
        help: String,
    },

    #[error("injected crash at point `{0}`")]
    #[diagnostic(code(loom::test::injected_crash))]
    InjectedCrash(&'static str),

    #[error("recipe manifest error in `{path}`: {reason}")]
    #[diagnostic(code(loom::recipe::invalid))]
    RecipeInvalid {
        path: PathBuf,
        reason: String,
        #[help]
        help: Option<String>,
    },

    #[error("lockfile `{path}` is out of date or missing ({reason})")]
    #[diagnostic(
        code(loom::lockfile::drift),
        help("Run `loom lock` to update `loom.lock` from `loom.toml`.")
    )]
    LockfileDrift { path: PathBuf, reason: String },

    #[error("artifact `{artifact}` is incompatible with declared platform(s): {reason}")]
    #[diagnostic(
        code(loom::recipe::platform_incompatible),
        help("Either restrict `platforms` in `loom.toml` (for example, `platforms = [\"linux\"]`) or fix the colliding/reserved entries upstream.")
    )]
    PlatformIncompatible { artifact: String, reason: String },

    #[error("archive trust-boundary violation: {reason}")]
    #[diagnostic(code(loom::archive::trust_boundary))]
    ArchiveViolation {
        reason: String,
        #[help]
        help: Option<String>,
    },

    #[error("network acquisition error for `{url}`: {reason}")]
    #[diagnostic(
        code(loom::acquire::network),
        help("Check network connectivity and the source URL, or retry with `--offline` if the artifact is already cached.")
    )]
    Network { url: String, reason: String },

    #[error("artifact `{name}` is not cached locally and `--offline` was specified")]
    #[diagnostic(
        code(loom::checkout::offline_miss),
        help("Run `loom fetch` while online to cache it locally, then optionally pin it with `loom pin lock:{name}`.")
    )]
    OfflineMiss { name: String },

    #[error("I/O error: {0}")]
    #[diagnostic(code(loom::io))]
    Io(#[from] std::io::Error),
}

impl LoomError {
    /// Four-value CLI exit code shared across human and `--json` modes (RFC 0005 §6):
    /// - `1`: general, I/O, or incomplete store error
    /// - `2`: policy, integrity, or compatibility refusal
    /// - `3`: ambiguous sync recovery (State 4)
    pub fn exit_code(&self) -> u8 {
        match self {
            LoomError::AmbiguousRecovery { .. } => 3,
            LoomError::LockfileDrift { .. }
            | LoomError::OfflineMiss { .. }
            | LoomError::AmbiguousRef { .. }
            | LoomError::PlatformIncompatible { .. }
            | LoomError::ArchiveViolation { .. }
            | LoomError::SyncPrecondition { .. }
            | LoomError::Projection { .. }
            | LoomError::BareSymlinkCheckout { .. }
            | LoomError::SymlinkInvalid { .. }
            | LoomError::DigestMismatch { .. }
            | LoomError::BlobNotFound(_)
            | LoomError::Wire(_)
            | LoomError::CatalogIntegrity(_)
            | LoomError::StoreSchemaTooNew { .. }
            | LoomError::StoreReadOnlyWal { .. }
            | LoomError::JsonUnsupported { .. } => 2,
            LoomError::Io(_)
            | LoomError::Network { .. }
            | LoomError::NotFound(_)
            | LoomError::NotCached { .. }
            | LoomError::Catalog(_)
            | LoomError::StoreIncomplete { .. }
            | LoomError::UnindexedMeta { .. }
            | LoomError::InvalidIdentifier { .. }
            | LoomError::InvalidRef { .. }
            | LoomError::RecipeInvalid { .. }
            | LoomError::TargetExists { .. }
            | LoomError::InsufficientSpace { .. }
            | LoomError::QuiescenceViolation { .. }
            | LoomError::DiffQuiescenceViolation { .. }
            | LoomError::PinAlreadyExists { .. }
            | LoomError::InjectedCrash(_) => 1,
        }
    }

    pub fn category(&self) -> ErrorCategory {
        match self {
            LoomError::AmbiguousRecovery { .. } => ErrorCategory::AmbiguousRecovery,
            LoomError::Io(_) => ErrorCategory::Io,
            LoomError::DigestMismatch { .. }
            | LoomError::BlobNotFound(_)
            | LoomError::Wire(_)
            | LoomError::CatalogIntegrity(_) => ErrorCategory::Integrity,
            LoomError::StoreSchemaTooNew { .. } | LoomError::StoreReadOnlyWal { .. } => {
                ErrorCategory::Compatibility
            }
            LoomError::LockfileDrift { .. }
            | LoomError::OfflineMiss { .. }
            | LoomError::AmbiguousRef { .. }
            | LoomError::PlatformIncompatible { .. }
            | LoomError::ArchiveViolation { .. }
            | LoomError::SyncPrecondition { .. }
            | LoomError::Projection { .. }
            | LoomError::BareSymlinkCheckout { .. }
            | LoomError::SymlinkInvalid { .. }
            | LoomError::JsonUnsupported { .. } => ErrorCategory::PolicyRefusal,
            LoomError::Network { .. }
            | LoomError::NotFound(_)
            | LoomError::NotCached { .. }
            | LoomError::Catalog(_)
            | LoomError::StoreIncomplete { .. }
            | LoomError::UnindexedMeta { .. }
            | LoomError::InvalidIdentifier { .. }
            | LoomError::InvalidRef { .. }
            | LoomError::RecipeInvalid { .. }
            | LoomError::TargetExists { .. }
            | LoomError::InsufficientSpace { .. }
            | LoomError::QuiescenceViolation { .. }
            | LoomError::DiffQuiescenceViolation { .. }
            | LoomError::PinAlreadyExists { .. }
            | LoomError::InjectedCrash(_) => ErrorCategory::General,
        }
    }

    pub fn to_error_detail(&self) -> ErrorDetail {
        let code = self
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "loom::error".to_owned());
        let help = self.help().map(|h| h.to_string());
        let path = match self {
            LoomError::SymlinkInvalid { path, .. }
            | LoomError::Projection { path, .. }
            | LoomError::BareSymlinkCheckout { path } => Some(path.clone()),
            LoomError::TargetExists { path }
            | LoomError::UnindexedMeta { path }
            | LoomError::SyncPrecondition { path, .. }
            | LoomError::QuiescenceViolation { path, .. }
            | LoomError::DiffQuiescenceViolation { path, .. }
            | LoomError::InsufficientSpace { path, .. }
            | LoomError::RecipeInvalid { path, .. }
            | LoomError::LockfileDrift { path, .. } => Some(path.to_string_lossy().into_owned()),
            LoomError::StoreIncomplete { root, .. } => Some(root.to_string_lossy().into_owned()),
            LoomError::StoreReadOnlyWal { catalog_path, .. } => {
                Some(catalog_path.to_string_lossy().into_owned())
            }
            _ => None,
        };
        let artifact = match self {
            LoomError::AmbiguousRef { name }
            | LoomError::PinAlreadyExists { name }
            | LoomError::OfflineMiss { name } => Some(name.clone()),
            LoomError::NotCached { artifact }
            | LoomError::PlatformIncompatible { artifact, .. } => Some(artifact.clone()),
            _ => None,
        };
        let op_uuid = match self {
            LoomError::AmbiguousRecovery { op_uuid, .. } => Some(op_uuid.clone()),
            _ => None,
        };
        let store_state = match self {
            LoomError::StoreIncomplete { .. } => Some("incomplete".to_owned()),
            LoomError::StoreSchemaTooNew { .. } | LoomError::StoreReadOnlyWal { .. } => {
                Some("incompatible".to_owned())
            }
            _ => None,
        };

        ErrorDetail {
            code,
            category: self.category(),
            message: self.to_string(),
            help,
            path,
            artifact,
            op_uuid,
            store_state,
        }
    }
}

pub type Result<T> = std::result::Result<T, LoomError>;
