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

pub type Result<T> = std::result::Result<T, LoomError>;
