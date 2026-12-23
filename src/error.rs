use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error, miette::Diagnostic)]
pub enum LoomError {
    #[error("wire format error: {0}")]
    #[diagnostic(code(loom::wire::invalid))]
    Wire(String),

    #[error("invalid identifier `{value}`: {reason}")]
    #[diagnostic(code(loom::reference::invalid_identifier))]
    InvalidIdentifier { value: String, reason: String },

    #[error("invalid reference `{input}`: {reason}")]
    #[diagnostic(code(loom::reference::invalid))]
    InvalidRef { input: String, reason: String },

    #[error("ambiguous reference `{name}` matches both a local pin and a project lockfile artifact")]
    #[diagnostic(
        code(loom::reference::ambiguous),
        help("Disambiguate using `pin:{name}` or `lock:{name}`, or pass `--manifest <path>`.")
    )]
    AmbiguousRef { name: String },

    #[error("artifact not found: {0}")]
    #[diagnostic(code(loom::store::not_found))]
    NotFound(String),

    #[error("chunk not found: {0}")]
    #[diagnostic(code(loom::blob::not_found))]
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
    #[diagnostic(code(loom::tree::symlink_invalid))]
    SymlinkInvalid { path: String, reason: String },

    #[error("target path projection error for `{path}`: {reason}")]
    #[diagnostic(code(loom::checkout::projection))]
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

    #[error("I/O error: {0}")]
    #[diagnostic(code(loom::io))]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, LoomError>;
