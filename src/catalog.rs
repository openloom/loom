use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;

use crate::blob::{BlobStore, LooseBlobStore};
use crate::error::{LoomError, Result};
use crate::fs_meta::{sync_dir_barrier, sync_file_barrier};
use crate::journal::{list_journal_files, read_journal_file};
use crate::meta::{MetaObject, MetaPin, PinState, SnapshotMetaExport, read_meta_file};
use crate::wire::{
    ChunkMap, FileDigest, KIND_CHUNK_MAP, KIND_TREE, MapDigest, SnapshotId, Tree, TreeDigest,
    TreeEntryKind,
};

pub const SCHEMA_USER_VERSION: i32 = 2;

/// Detect whether `path` resides strictly inside a removable/external volume root whose
/// absence indicates an unmounted volume rather than a deleted project directory (RFC 0006 §5).
/// Always ensures the returned volume root is a strict ancestor of `path` (at least one
/// non-empty trailing component follows the volume root).
pub fn detect_volume_root(path: &Path) -> Option<String> {
    let s = path.to_string_lossy();
    // macOS external/removable volumes: `/Volumes/<name>/...`
    if let Some(rest) = s.strip_prefix("/Volumes/") {
        let mut parts = rest.split('/');
        if let (Some(vol), Some(child)) = (parts.next(), parts.next())
            && !vol.is_empty()
            && !child.is_empty()
        {
            return Some(format!("/Volumes/{vol}"));
        }
    }
    // Linux removable mounts: `/mnt/<name>/...`, `/media/<user>/<name>/...`, `/run/media/<user>/<name>/...`
    if let Some(rest) = s.strip_prefix("/mnt/") {
        let mut parts = rest.split('/');
        if let (Some(vol), Some(child)) = (parts.next(), parts.next())
            && !vol.is_empty()
            && !child.is_empty()
        {
            return Some(format!("/mnt/{vol}"));
        }
    }
    for prefix in ["/run/media/", "/media/"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let mut parts = rest.split('/');
            if let (Some(a), Some(b), Some(child)) = (parts.next(), parts.next(), parts.next())
                && !a.is_empty()
                && !b.is_empty()
                && !child.is_empty()
            {
                return Some(format!("{prefix}{a}/{b}"));
            }
        }
    }
    // Windows drive roots (`E:\...` or `\\?\E:\...`) and UNC shares (`\\server\share\...`).
    let win_raw = s
        .strip_prefix(r"\\?\UNC\")
        .map(|u| format!(r"\\{u}"))
        .unwrap_or_else(|| s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned());
    if let Some(unc) = win_raw.strip_prefix(r"\\") {
        let mut parts = unc.split('\\');
        if let (Some(server), Some(share), Some(child)) = (parts.next(), parts.next(), parts.next())
            && !server.is_empty()
            && !share.is_empty()
            && !child.is_empty()
        {
            return Some(format!(r"\\{server}\{share}"));
        }
    } else {
        let bytes = win_raw.as_bytes();
        if bytes.len() >= 4
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
        {
            let drive = (bytes[0] as char).to_ascii_uppercase();
            // Treat non-C: drive letters as external/removable volume roots.
            if drive != 'C' {
                return Some(format!(r"{drive}:\"));
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct StorePaths {
    pub root: PathBuf,
    pub chunks_dir: PathBuf,
    pub snapshots_dir: PathBuf,
    pub catalog_path: PathBuf,
    pub journal_dir: PathBuf,
    pub tmp_dir: PathBuf,
    pub lock_path: PathBuf,
}

impl StorePaths {
    pub fn resolve(cli_override: Option<PathBuf>) -> Result<Self> {
        let root = if let Some(p) = cli_override {
            p
        } else if let Ok(env_p) = std::env::var("LOOM_STORE") {
            PathBuf::from(env_p)
        } else {
            let home = dirs::home_dir().ok_or_else(|| {
                LoomError::Catalog("could not determine user home directory".to_owned())
            })?;
            home.join(".loom").join("store").join("v1")
        };
        Ok(Self::from_root(root))
    }

    pub fn from_root(root: PathBuf) -> Self {
        Self {
            chunks_dir: root.join("chunks"),
            snapshots_dir: root.join("snapshots"),
            catalog_path: root.join("catalog.sqlite"),
            journal_dir: root.join("journal"),
            tmp_dir: root.join("tmp"),
            lock_path: root.join("lock"),
            root,
        }
    }

    pub fn ensure_layout(&self) -> Result<()> {
        fs::create_dir_all(&self.root)?;
        fs::create_dir_all(&self.chunks_dir)?;
        fs::create_dir_all(&self.snapshots_dir)?;
        fs::create_dir_all(&self.journal_dir)?;
        fs::create_dir_all(&self.tmp_dir)?;
        Ok(())
    }
}

/// OS `flock` guard. Never performs in-place `LOCK_SH -> LOCK_EX` upgrades;
/// callers drop `SharedLock` before calling `acquire_exclusive`.
pub struct SharedLock {
    file: File,
}

pub struct ExclusiveLock {
    file: File,
}

impl Drop for SharedLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl Drop for ExclusiveLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl StorePaths {
    /// Returns `true` if any Loom store state (`catalog.sqlite`, `chunks/`, `snapshots/`,
    /// `journal/`, or `lock`) already exists on disk. Never creates directories or files.
    pub fn exists_on_disk(&self) -> bool {
        self.catalog_path.exists()
            || self.lock_path.exists()
            || self.chunks_dir.exists()
            || self.snapshots_dir.exists()
            || self.journal_dir.exists()
    }

    /// Acquire a shared lock ONLY if the lock file already exists on disk.
    /// Never creates directories or files, preserving strictly non-creating reads.
    pub fn try_acquire_shared_existing(&self) -> Result<Option<SharedLock>> {
        if !self.lock_path.exists() {
            return Ok(None);
        }
        let file = OpenOptions::new().read(true).open(&self.lock_path)?;
        file.lock_shared()?;
        Ok(Some(SharedLock { file }))
    }

    pub fn acquire_shared(&self) -> Result<SharedLock> {
        let file = if self.lock_path.exists() {
            OpenOptions::new().read(true).open(&self.lock_path)?
        } else {
            self.ensure_layout()?;
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&self.lock_path)?
        };
        file.lock_shared()?;
        Ok(SharedLock { file })
    }

    pub fn acquire_exclusive(&self) -> Result<ExclusiveLock> {
        self.ensure_layout()?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.lock_path)?;
        file.lock()?;
        Ok(ExclusiveLock { file })
    }
}

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[derive(Debug, Clone)]
pub struct SnapshotRow {
    pub snapshot_id: SnapshotId,
    pub root_tree_digest: TreeDigest,
    pub origin: String,
    pub created_at: i64,
    pub logical_bytes: u64,
    pub recipe_digest: Option<[u8; 32]>,
    pub source_summary: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PinRow {
    pub pin_id: i64,
    pub snapshot_id: SnapshotId,
    pub name: Option<String>,
    pub state: PinState,
    pub op_uuid: Option<String>,
    pub pinned_at: i64,
    pub reason: Option<String>,
}

pub struct Catalog {
    conn: Connection,
    readonly: bool,
    schema_version: i32,
}

/// How a read-only catalog connection was opened (RFC 0005 §1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogReadMode {
    /// Opened with `SQLITE_OPEN_READ_ONLY`; committed-but-uncheckpointed WAL
    /// frames are visible.
    LiveWal,
    /// Opened with `file:<escaped>?immutable=1` on a read-only mount after
    /// verifying that no non-empty `catalog.sqlite-wal` exists.
    ImmutableNoWal,
}

/// Read-only store handle holding an optional existing shared flock.
pub struct ReadOnlyStore {
    pub paths: StorePaths,
    pub catalog: Catalog,
    pub schema_version: i32,
    pub open_mode: CatalogReadMode,
    _shared_lock: Option<SharedLock>,
}

/// Exhaustive, strictly non-creating classification of a Loom store directory (RFC 0005 §1).
pub enum StoreOpenState {
    /// No Loom store files (`catalog.sqlite`, `lock`, `chunks/`, `snapshots/`,
    /// `journal/`) exist at `paths.root`.
    Absent,
    /// Some store state exists on disk, but `catalog.sqlite` is missing.
    IncompleteMissingCatalog { present_entries: Vec<String> },
    /// `catalog.sqlite` exists, but `PRAGMA user_version` is `0`.
    UninitializedSchema,
    /// `catalog.sqlite` has `PRAGMA user_version > SCHEMA_USER_VERSION`.
    NewerSchemaVersion {
        found: i32,
        supported: i32,
        binary_version: String,
        binary_path: Option<PathBuf>,
    },
    /// `catalog.sqlite` could only be opened in immutable mode, and a non-empty
    /// `catalog.sqlite-wal` file is present on disk.
    ReadOnlyUncheckpointedWal { wal_path: PathBuf, wal_bytes: u64 },
    /// Catalog opened cleanly at a supported schema version.
    Ready(Box<ReadOnlyStore>),
}

impl StoreOpenState {
    /// Stable RFC 0005 `store.state` and `store.state_detail` strings.
    pub fn state_strings(&self) -> (&'static str, Option<&'static str>) {
        match self {
            StoreOpenState::Absent => ("absent", None),
            StoreOpenState::IncompleteMissingCatalog { .. } => {
                ("incomplete", Some("missing_catalog"))
            }
            StoreOpenState::UninitializedSchema => ("incomplete", Some("uninitialized_schema")),
            StoreOpenState::NewerSchemaVersion { .. } => {
                ("incompatible", Some("newer_schema_version"))
            }
            StoreOpenState::ReadOnlyUncheckpointedWal { .. } => {
                ("incompatible", Some("readonly_uncheckpointed_wal"))
            }
            StoreOpenState::Ready(_) => ("ready", None),
        }
    }

    /// Convert a non-`Ready`, non-`Absent` open state into its canonical typed [`LoomError`].
    pub fn into_error(&self, paths: &StorePaths) -> Option<LoomError> {
        match self {
            StoreOpenState::Absent | StoreOpenState::Ready(_) => None,
            StoreOpenState::IncompleteMissingCatalog { present_entries } => {
                Some(LoomError::StoreIncomplete {
                    root: paths.root.clone(),
                    reason: format!(
                        "missing `catalog.sqlite` (found: {})",
                        present_entries.join(", ")
                    ),
                })
            }
            StoreOpenState::UninitializedSchema => Some(LoomError::StoreIncomplete {
                root: paths.root.clone(),
                reason: "`catalog.sqlite` exists but is uninitialized (schema version 0)".to_owned(),
            }),
            StoreOpenState::NewerSchemaVersion {
                found,
                supported,
                binary_version,
                binary_path,
            } => Some(LoomError::StoreSchemaTooNew {
                found: *found,
                supported: *supported,
                binary_version: binary_version.clone(),
                binary_path: binary_path.clone(),
            }),
            StoreOpenState::ReadOnlyUncheckpointedWal {
                wal_path,
                wal_bytes,
            } => Some(LoomError::StoreReadOnlyWal {
                catalog_path: paths.catalog_path.clone(),
                wal_path: wal_path.clone(),
                wal_bytes: *wal_bytes,
            }),
        }
    }
}

fn check_schema_version_compatible(ver: i32) -> Result<()> {
    if ver > SCHEMA_USER_VERSION {
        return Err(LoomError::StoreSchemaTooNew {
            found: ver,
            supported: SCHEMA_USER_VERSION,
            binary_version: env!("CARGO_PKG_VERSION").to_owned(),
            binary_path: std::env::current_exe().ok(),
        });
    }
    Ok(())
}

fn wal_path_for(catalog_path: &Path) -> PathBuf {
    let mut os = catalog_path.as_os_str().to_os_string();
    os.push("-wal");
    PathBuf::from(os)
}

/// Check whether `catalog.sqlite-wal` exists and is non-empty without losing non-UTF-8
/// path bytes or failing open on `fs::metadata` errors (other than `NotFound`).
fn check_non_empty_wal(catalog_path: &Path) -> Result<Option<(PathBuf, u64)>> {
    let wal_path = wal_path_for(catalog_path);
    match fs::metadata(&wal_path) {
        Ok(m) if m.len() > 0 => Ok(Some((wal_path, m.len()))),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(LoomError::Io(e)),
    }
}

/// Strictly non-creating read-only store open (RFC 0005 §1).
///
/// Never creates directories, `lock`, `catalog.sqlite`, or WAL files, never upgrades
/// locks, and never runs startup recovery.
pub fn open_store_readonly(paths: &StorePaths) -> Result<StoreOpenState> {
    let mut present_entries = Vec::new();
    for (label, path) in [
        ("catalog.sqlite", &paths.catalog_path),
        ("lock", &paths.lock_path),
        ("chunks/", &paths.chunks_dir),
        ("snapshots/", &paths.snapshots_dir),
        ("journal/", &paths.journal_dir),
    ] {
        if path.exists() {
            present_entries.push(label.to_owned());
        }
    }

    if present_entries.is_empty() {
        return Ok(StoreOpenState::Absent);
    }

    let shared_lock = paths.try_acquire_shared_existing()?;

    if !paths.catalog_path.exists() {
        return Ok(StoreOpenState::IncompleteMissingCatalog { present_entries });
    }

    let is_readonly_open_err = |e: &rusqlite::Error| {
        matches!(
            e.sqlite_error_code(),
            Some(rusqlite::ErrorCode::ReadOnly | rusqlite::ErrorCode::CannotOpen)
        )
    };

    let classify_version = |ver: i32,
                            conn: Connection,
                            open_mode: CatalogReadMode,
                            shared_lock: Option<SharedLock>|
     -> StoreOpenState {
        if ver > SCHEMA_USER_VERSION {
            return StoreOpenState::NewerSchemaVersion {
                found: ver,
                supported: SCHEMA_USER_VERSION,
                binary_version: env!("CARGO_PKG_VERSION").to_owned(),
                binary_path: std::env::current_exe().ok(),
            };
        }
        if ver == 0 {
            return StoreOpenState::UninitializedSchema;
        }
        StoreOpenState::Ready(Box::new(ReadOnlyStore {
            paths: paths.clone(),
            catalog: Catalog {
                conn,
                readonly: true,
                schema_version: ver,
            },
            schema_version: ver,
            open_mode,
            _shared_lock: shared_lock,
        }))
    };

    let try_immutable = |shared_lock: Option<SharedLock>| -> Result<StoreOpenState> {
        if let Some((wal_path, wal_bytes)) = check_non_empty_wal(&paths.catalog_path)? {
            return Ok(StoreOpenState::ReadOnlyUncheckpointedWal {
                wal_path,
                wal_bytes,
            });
        }
        let escaped = escape_sqlite_uri_path(&paths.catalog_path);
        let uri = format!("file:{escaped}?immutable=1");
        let conn = Connection::open_with_flags(
            &uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
        let ver: i32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        Ok(classify_version(
            ver,
            conn,
            CatalogReadMode::ImmutableNoWal,
            shared_lock,
        ))
    };

    match Connection::open_with_flags(&paths.catalog_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(c) => {
            let _ = c.busy_timeout(Duration::from_millis(5000));
            match c.query_row("PRAGMA user_version;", [], |r| r.get::<_, i32>(0)) {
                Ok(ver) => Ok(classify_version(
                    ver,
                    c,
                    CatalogReadMode::LiveWal,
                    shared_lock,
                )),
                Err(e) if is_readonly_open_err(&e) => try_immutable(shared_lock),
                Err(e) => Err(LoomError::Catalog(e.to_string())),
            }
        }
        Err(e) if is_readonly_open_err(&e) => try_immutable(shared_lock),
        Err(e) => Err(LoomError::Catalog(e.to_string())),
    }
}

impl Catalog {
    pub fn open_writable(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).map_err(|e| LoomError::Catalog(e.to_string()))?;
        conn.busy_timeout(Duration::from_millis(5000))
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;",
        )
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
        #[cfg(target_os = "macos")]
        {
            conn.execute_batch("PRAGMA fullfsync = ON;")
                .map_err(|e| LoomError::Catalog(e.to_string()))?;
        }
        let mut cat = Self {
            conn,
            readonly: false,
            schema_version: SCHEMA_USER_VERSION,
        };
        cat.init_or_check_schema()?;
        Ok(cat)
    }

    /// Open an existing catalog read-only without ever creating `catalog.sqlite` or mutating
    /// its schema. Returns `Ok(None)` if `path` does not exist.
    ///
    /// Prefers `SQLITE_OPEN_READ_ONLY` so committed-but-uncheckpointed WAL frames remain visible.
    /// Falls back to `?immutable=1` ONLY on read-only / cannot-open errors when no non-empty
    /// `-wal` file is present (so stale pre-WAL rows are never served silently).
    pub fn open_readonly_consistent(path: &Path) -> Result<Option<Self>> {
        if !path.exists() {
            return Ok(None);
        }
        let is_readonly_open_err = |e: &rusqlite::Error| {
            matches!(
                e.sqlite_error_code(),
                Some(rusqlite::ErrorCode::ReadOnly | rusqlite::ErrorCode::CannotOpen)
            )
        };
        let fallback_immutable = || -> Result<Self> {
            if let Some((wal_path, wal_bytes)) = check_non_empty_wal(path)? {
                return Err(LoomError::StoreReadOnlyWal {
                    catalog_path: path.to_path_buf(),
                    wal_path,
                    wal_bytes,
                });
            }
            Self::open_readonly(path)
        };

        let (conn, ver) = match Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            Ok(c) => {
                let _ = c.busy_timeout(Duration::from_millis(5000));
                match c.query_row("PRAGMA user_version;", [], |r| r.get::<_, i32>(0)) {
                    Ok(ver) => {
                        check_schema_version_compatible(ver)?;
                        if ver == 0 {
                            return Err(LoomError::StoreIncomplete {
                                root: path.parent().unwrap_or(path).to_path_buf(),
                                reason: "`catalog.sqlite` exists but is uninitialized (schema version 0)".to_owned(),
                            });
                        }
                        (c, ver)
                    }
                    Err(e) if is_readonly_open_err(&e) => return Ok(Some(fallback_immutable()?)),
                    Err(e) => return Err(LoomError::Catalog(e.to_string())),
                }
            }
            Err(e) if is_readonly_open_err(&e) => return Ok(Some(fallback_immutable()?)),
            Err(e) => return Err(LoomError::Catalog(e.to_string())),
        };
        Ok(Some(Self {
            conn,
            readonly: true,
            schema_version: ver,
        }))
    }

    pub fn open_readonly(path: &Path) -> Result<Self> {
        let escaped = escape_sqlite_uri_path(path);
        let uri = format!("file:{escaped}?immutable=1");
        let conn = Connection::open_with_flags(
            &uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
        let ver: i32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        check_schema_version_compatible(ver)?;
        if ver == 0 {
            return Err(LoomError::StoreIncomplete {
                root: path.parent().unwrap_or(path).to_path_buf(),
                reason: "`catalog.sqlite` exists but is uninitialized (schema version 0)".to_owned(),
            });
        }
        Ok(Self {
            conn,
            readonly: true,
            schema_version: ver,
        })
    }

    pub fn is_readonly(&self) -> bool {
        self.readonly
    }

    pub fn schema_version(&self) -> i32 {
        self.schema_version
    }

    fn init_or_check_schema(&mut self) -> Result<()> {
        let ver: i32 = self
            .conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        check_schema_version_compatible(ver)?;
        if ver == 0 {
            self.conn
                .execute_batch(SCHEMA_DDL)
                .map_err(|e| LoomError::Catalog(e.to_string()))?;
            self.conn
                .execute_batch(&format!("PRAGMA user_version = {SCHEMA_USER_VERSION};"))
                .map_err(|e| LoomError::Catalog(e.to_string()))?;
            self.schema_version = SCHEMA_USER_VERSION;
        } else if ver == 1 {
            // Additive v1 -> v2 migration (RFC 0006 §5) inside one transaction.
            let tx = self
                .conn
                .transaction()
                .map_err(|e| LoomError::Catalog(e.to_string()))?;
            tx.execute_batch(
                "ALTER TABLE pins ADD COLUMN reason TEXT;
                 ALTER TABLE lockfile_roots ADD COLUMN volume_root TEXT;
                 PRAGMA user_version = 2;",
            )
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
            tx.commit()
                .map_err(|e| LoomError::Catalog(e.to_string()))?;
            self.schema_version = SCHEMA_USER_VERSION;
        } else {
            self.schema_version = ver;
        }
        Ok(())
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    pub fn get_tree(&self, digest: TreeDigest) -> Result<Option<Tree>> {
        let bytes: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT bytes FROM objects WHERE kind = ?1 AND digest = ?2",
                params![KIND_TREE, digest.as_bytes().as_slice()],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        match bytes {
            Some(b) => {
                let actual = TreeDigest(*blake3::hash(&b).as_bytes());
                if actual != digest {
                    return Err(LoomError::DigestMismatch {
                        kind: "Tree object",
                        expected: digest.to_canonical(),
                        actual: actual.to_canonical(),
                    });
                }
                Ok(Some(Tree::decode(&b)?))
            }
            None => Ok(None),
        }
    }

    pub fn get_object_bytes(&self, kind: u8, digest: &[u8; 32]) -> Result<Option<Vec<u8>>> {
        self.conn
            .query_row(
                "SELECT bytes FROM objects WHERE kind = ?1 AND digest = ?2",
                params![kind, digest.as_slice()],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| LoomError::Catalog(e.to_string()))
    }

    pub fn get_chunk_map(&self, digest: MapDigest) -> Result<Option<ChunkMap>> {
        let bytes = self.get_object_bytes(KIND_CHUNK_MAP, digest.as_bytes())?;
        match bytes {
            Some(b) => {
                let actual = MapDigest(*blake3::hash(&b).as_bytes());
                if actual != digest {
                    return Err(LoomError::DigestMismatch {
                        kind: "ChunkMap object",
                        expected: digest.to_canonical(),
                        actual: actual.to_canonical(),
                    });
                }
                Ok(Some(ChunkMap::decode(&b)?))
            }
            None => Ok(None),
        }
    }

    pub fn lookup_snapshot_map(
        &self,
        snapshot_id: &SnapshotId,
        file_digest: FileDigest,
    ) -> Result<Option<MapDigest>> {
        let bytes: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT map_digest FROM snapshot_maps WHERE snapshot_id = ?1 AND file_digest = ?2",
                params![snapshot_id.as_str(), file_digest.as_bytes().as_slice()],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        match bytes {
            Some(b) => Ok(Some(MapDigest(vec_to_32(b, "snapshot_maps.map_digest")?))),
            None => Ok(None),
        }
    }

    pub fn lookup_chunk_map_any_profile(&self, file_digest: FileDigest) -> Result<Option<MapDigest>> {
        let bytes: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT map_digest FROM chunk_map_index WHERE file_digest = ?1 ORDER BY profile_id ASC LIMIT 1",
                params![file_digest.as_bytes().as_slice()],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        match bytes {
            Some(b) => Ok(Some(MapDigest(vec_to_32(b, "chunk_map_index.map_digest")?))),
            None => Ok(None),
        }
    }

    pub fn get_snapshot(&self, snapshot_id: &SnapshotId) -> Result<Option<SnapshotRow>> {
        self.conn
            .query_row(
                "SELECT snapshot_id, root_tree_digest, origin, created_at, logical_bytes, recipe_digest, source_summary
                 FROM snapshots WHERE snapshot_id = ?1",
                params![snapshot_id.as_str()],
                row_to_snapshot,
            )
            .optional()
            .map_err(|e| LoomError::Catalog(e.to_string()))
    }

    pub fn get_active_pin_by_name(&self, name: &str) -> Result<Option<PinRow>> {
        let sql = if self.schema_version >= 2 {
            "SELECT pin_id, snapshot_id, name, state, op_uuid, pinned_at, reason
             FROM pins WHERE name = ?1 AND state = 'active'"
        } else {
            "SELECT pin_id, snapshot_id, name, state, op_uuid, pinned_at, NULL
             FROM pins WHERE name = ?1 AND state = 'active'"
        };
        self.conn
            .query_row(sql, params![name], row_to_pin)
            .optional()
            .map_err(|e| LoomError::Catalog(e.to_string()))
    }

    pub fn pin_name_is_taken(&self, name: &str) -> Result<bool> {
        let count: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM pins WHERE name = ?1",
                params![name],
                |r| r.get(0),
            )
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        Ok(count > 0)
    }

    pub fn list_pins_for_snapshot(&self, snapshot_id: &SnapshotId) -> Result<Vec<PinRow>> {
        let sql = if self.schema_version >= 2 {
            "SELECT pin_id, snapshot_id, name, state, op_uuid, pinned_at, reason
             FROM pins WHERE snapshot_id = ?1 ORDER BY pin_id ASC"
        } else {
            "SELECT pin_id, snapshot_id, name, state, op_uuid, pinned_at, NULL
             FROM pins WHERE snapshot_id = ?1 ORDER BY pin_id ASC"
        };
        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        let rows = stmt
            .query_map(params![snapshot_id.as_str()], row_to_pin)
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| LoomError::Catalog(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn find_trees_by_hex_prefix(&self, hex_prefix: &str) -> Result<Vec<TreeDigest>> {
        let mut stmt = self
            .conn
            .prepare("SELECT digest FROM objects WHERE kind = ?1")
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        let rows = stmt
            .query_map(params![KIND_TREE], |r| r.get::<_, Vec<u8>>(0))
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        let mut matches = Vec::new();
        for r in rows {
            let bytes = r.map_err(|e| LoomError::Catalog(e.to_string()))?;
            let arr: [u8; 32] = bytes.try_into().expect("32 bytes");
            let dig = TreeDigest(arr);
            if dig.to_hex().starts_with(hex_prefix) {
                matches.push(dig);
            }
        }
        Ok(matches)
    }

    /// Commit objects, indexes, snapshot, snapshot_maps, and optional pin in one transaction.
    pub fn commit_snapshot(
        &mut self,
        snap: &SnapshotRow,
        trees: &[(TreeDigest, Tree, Vec<u8>)],
        maps: &[(MapDigest, ChunkMap, Vec<u8>)],
        snapshot_maps: &[(FileDigest, MapDigest)],
        pin: Option<&MetaPin>,
    ) -> Result<()> {
        let tx = self
            .conn
            .transaction()
            .map_err(|e| LoomError::Catalog(e.to_string()))?;

        insert_objects_and_indexes_tx(&tx, trees, maps)?;
        insert_snapshot_and_maps_tx(&tx, snap, snapshot_maps)?;

        if let Some(p) = pin {
            insert_pin_tx(&tx, &snap.snapshot_id, p)?;
        }

        tx.commit()
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        Ok(())
    }

    /// Build a complete `SnapshotMetaExport` from the current catalog state for `snapshot_id`.
    pub fn build_meta_export(
        &self,
        snapshot_id: &SnapshotId,
        generation: u64,
        override_pins: Option<Vec<MetaPin>>,
    ) -> Result<SnapshotMetaExport> {
        let snap = self
            .get_snapshot(snapshot_id)?
            .ok_or_else(|| LoomError::NotFound(snapshot_id.to_string()))?;
        let pins = match override_pins {
            Some(p) => p,
            None => self
                .list_pins_for_snapshot(snapshot_id)?
                .into_iter()
                .map(|r| MetaPin {
                    name: r.name,
                    state: r.state,
                    op_uuid: r.op_uuid,
                    pinned_at: r.pinned_at,
                    reason: r.reason,
                })
                .collect(),
        };

        // Load snapshot_maps
        let mut sm_stmt = self
            .conn
            .prepare(
                "SELECT file_digest, map_digest FROM snapshot_maps WHERE snapshot_id = ?1 ORDER BY file_digest ASC",
            )
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        let sm_rows = sm_stmt
            .query_map(params![snapshot_id.as_str()], |r| {
                let fd: Vec<u8> = r.get(0)?;
                let md: Vec<u8> = r.get(1)?;
                Ok((
                    FileDigest(fd.try_into().expect("32")),
                    MapDigest(md.try_into().expect("32")),
                ))
            })
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        let mut snapshot_maps = Vec::new();
        for r in sm_rows {
            snapshot_maps.push(r.map_err(|e| LoomError::Catalog(e.to_string()))?);
        }

        // Collect transitive Tree + ChunkMap object closure
        let mut objects_map: BTreeMap<(u8, [u8; 32]), Vec<u8>> = BTreeMap::new();
        let mut stack = vec![snap.root_tree_digest];
        while let Some(td) = stack.pop() {
            if objects_map.contains_key(&(KIND_TREE, *td.as_bytes())) {
                continue;
            }
            let bytes = self
                .get_object_bytes(KIND_TREE, td.as_bytes())?
                .ok_or_else(|| LoomError::NotFound(td.to_canonical()))?;
            let tree = Tree::decode(&bytes)?;
            for entry in &tree.entries {
                if let TreeEntryKind::Directory { tree_digest } = &entry.kind {
                    stack.push(*tree_digest);
                }
            }
            objects_map.insert((KIND_TREE, *td.as_bytes()), bytes);
        }
        for &(_, md) in &snapshot_maps {
            if objects_map.contains_key(&(KIND_CHUNK_MAP, *md.as_bytes())) {
                continue;
            }
            let bytes = self
                .get_object_bytes(KIND_CHUNK_MAP, md.as_bytes())?
                .ok_or_else(|| LoomError::NotFound(md.to_canonical()))?;
            objects_map.insert((KIND_CHUNK_MAP, *md.as_bytes()), bytes);
        }

        let objects = objects_map
            .into_iter()
            .map(|((kind, digest), bytes)| MetaObject {
                kind,
                digest,
                bytes,
            })
            .collect();

        Ok(SnapshotMetaExport {
            generation,
            snapshot_id: snap.snapshot_id,
            root_tree_digest: snap.root_tree_digest,
            origin: snap.origin,
            created_at: snap.created_at,
            logical_bytes: snap.logical_bytes,
            recipe_digest: snap.recipe_digest,
            source_summary: snap.source_summary,
            pins,
            snapshot_maps,
            objects,
        })
    }

    /// Durable Tier 2 `lockfile_roots` upsert (RFC 0004 §5): written ONLY on insert or when the
    /// mapped `(snapshot_id, tree_digest, recipe_digest)` changes. Uses normal busy timeout on
    /// writable stores (never silently dropped on `SQLITE_BUSY`); skipped cleanly on read-only stores.
    pub fn upsert_lockfile_root_durable(
        &self,
        lockfile_path: &Path,
        artifact_name: &str,
        snapshot_id: &SnapshotId,
        tree_digest: TreeDigest,
        recipe_digest_bytes: &[u8; 32],
    ) -> Result<()> {
        if self.readonly {
            return Ok(());
        }
        let path_str = lockfile_path.to_string_lossy();
        let existing: Option<(String, Vec<u8>, Vec<u8>)> = self
            .conn
            .query_row(
                "SELECT snapshot_id, tree_digest, recipe_digest FROM lockfile_roots
                 WHERE lockfile_path = ?1 AND artifact_name = ?2",
                params![path_str.as_ref(), artifact_name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| LoomError::Catalog(e.to_string()))?;

        if let Some((ex_sid, ex_td, ex_rd)) = existing
            && ex_sid == snapshot_id.as_str()
            && ex_td.as_slice() == tree_digest.as_bytes()
            && ex_rd.as_slice() == recipe_digest_bytes
        {
            return Ok(());
        }

        let now = unix_now();
        let volume_root = detect_volume_root(lockfile_path);
        self.conn
            .execute(
                "INSERT INTO lockfile_roots
                 (lockfile_path, artifact_name, snapshot_id, tree_kind, tree_digest, recipe_digest, last_seen_at, volume_root)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(lockfile_path, artifact_name) DO UPDATE SET
                   snapshot_id = excluded.snapshot_id,
                   tree_digest = excluded.tree_digest,
                   recipe_digest = excluded.recipe_digest,
                   last_seen_at = excluded.last_seen_at,
                   volume_root = excluded.volume_root",
                params![
                    path_str.as_ref(),
                    artifact_name,
                    snapshot_id.as_str(),
                    KIND_TREE,
                    tree_digest.as_bytes().as_slice(),
                    recipe_digest_bytes.as_slice(),
                    now,
                    volume_root.as_deref()
                ],
            )
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        Ok(())
    }

    /// Prune any `lockfile_roots` rows for `lockfile_path` whose `artifact_name` is no longer in
    /// `keep_names` (RFC 0004 §5: replacing stale rows for that `lockfile_path`).
    pub fn prune_stale_lockfile_rows(
        &self,
        lockfile_path: &Path,
        keep_names: &HashSet<String>,
    ) -> Result<()> {
        if self.readonly {
            return Ok(());
        }
        let path_str = lockfile_path.to_string_lossy();
        let mut stmt = self
            .conn
            .prepare("SELECT artifact_name FROM lockfile_roots WHERE lockfile_path = ?1")
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        let existing: Vec<String> = stmt
            .query_map(params![path_str.as_ref()], |r| r.get(0))
            .map_err(|e| LoomError::Catalog(e.to_string()))?
            .collect::<std::result::Result<_, _>>()
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        drop(stmt);
        for name in existing {
            if !keep_names.contains(&name) {
                self.conn
                    .execute(
                        "DELETE FROM lockfile_roots WHERE lockfile_path = ?1 AND artifact_name = ?2",
                        params![path_str.as_ref(), name],
                    )
                    .map_err(|e| LoomError::Catalog(e.to_string()))?;
            }
        }
        Ok(())
    }

    /// Find an existing snapshot whose `root_tree_digest == tree_digest` (preferring `remote_recipe`
    /// snapshots, then newest).
    pub fn find_snapshot_for_tree(&self, tree_digest: TreeDigest) -> Result<Option<SnapshotRow>> {
        self.conn
            .query_row(
                "SELECT snapshot_id, root_tree_digest, origin, created_at, logical_bytes, recipe_digest, source_summary
                 FROM snapshots
                 WHERE root_tree_digest = ?1
                 ORDER BY CASE origin WHEN 'remote_recipe' THEN 0 ELSE 1 END, created_at DESC
                 LIMIT 1",
                params![tree_digest.as_bytes().as_slice()],
                row_to_snapshot,
            )
            .optional()
            .map_err(|e| LoomError::Catalog(e.to_string()))
    }

    /// Initialize or update `usage.acquisition_cost` on snapshot creation (called under `LOCK_EX`).
    pub fn upsert_usage_cost(&self, snapshot_id: &SnapshotId, acquisition_cost: f64) -> Result<()> {
        if self.readonly {
            return Ok(());
        }
        let now = unix_now();
        self.conn
            .execute(
                "INSERT INTO usage (snapshot_id, last_used_at, use_count, decayed_freq, acquisition_cost)
                 VALUES (?1, ?2, 1, 1.0, ?3)
                 ON CONFLICT(snapshot_id) DO UPDATE SET
                   last_used_at = excluded.last_used_at,
                   use_count = usage.use_count + 1,
                   decayed_freq = usage.decayed_freq + 1.0,
                   acquisition_cost = MAX(usage.acquisition_cost, excluded.acquisition_cost)",
                params![snapshot_id.as_str(), now, acquisition_cost.max(1.0)],
            )
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        Ok(())
    }

    /// Best-effort advisory usage bump (`50 ms` busy timeout, silently ignored on `SQLITE_BUSY` or read-only).
    pub fn record_advisory_usage(&self, snapshot_id: &SnapshotId) {
        if self.readonly {
            return;
        }
        let _ = self.conn.busy_timeout(Duration::from_millis(50));
        let now = unix_now();
        let _ = self.conn.execute(
            "INSERT INTO usage (snapshot_id, last_used_at, use_count, decayed_freq, acquisition_cost)
             VALUES (?1, ?2, 1, 1.0, 1.0)
             ON CONFLICT(snapshot_id) DO UPDATE SET
               last_used_at = excluded.last_used_at,
               use_count = usage.use_count + 1,
               decayed_freq = usage.decayed_freq + 1.0",
            params![snapshot_id.as_str(), now],
        );
        let _ = self.conn.busy_timeout(Duration::from_millis(5000));
    }

    /// Promote a `'reserved'` pin (from RFC 0003 sync) to `'active'` idempotently.
    pub fn activate_reserved_pin(&mut self, op_uuid: &str) -> Result<()> {
        self.conn
            .execute(
                "UPDATE pins SET state = 'active', op_uuid = NULL WHERE op_uuid = ?1 AND state = 'reserved'",
                params![op_uuid],
            )
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        Ok(())
    }

    /// Release a `'reserved'` pin by `op_uuid` idempotently.
    pub fn release_reserved_pin(&mut self, op_uuid: &str) -> Result<()> {
        self.conn
            .execute(
                "DELETE FROM pins WHERE op_uuid = ?1 AND state = 'reserved'",
                params![op_uuid],
            )
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        Ok(())
    }

    /// Ensure an active named pin exists for `snapshot_id` (used for idempotent State 3a recovery).
    pub fn ensure_active_pin_for_sync(
        &mut self,
        snapshot_id: &SnapshotId,
        name: &str,
        op_uuid: &str,
        reason: Option<&str>,
    ) -> Result<()> {
        let tx = self
            .conn
            .transaction()
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        let updated = tx
            .execute(
                "UPDATE pins SET state = 'active', op_uuid = NULL WHERE op_uuid = ?1 AND state = 'reserved'",
                params![op_uuid],
            )
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        if updated == 0 {
            let exists: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM pins WHERE snapshot_id = ?1 AND name = ?2 AND state = 'active'",
                    params![snapshot_id.as_str(), name],
                    |r| r.get(0),
                )
                .map_err(|e| LoomError::Catalog(e.to_string()))?;
            if exists == 0 {
                tx.execute(
                    "INSERT INTO pins (snapshot_id, name, state, op_uuid, pinned_at, reason) VALUES (?1, ?2, 'active', NULL, ?3, ?4)",
                    params![snapshot_id.as_str(), name, unix_now(), reason],
                )
                .map_err(|e| LoomError::Catalog(e.to_string()))?;
            }
        }
        tx.commit()
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        Ok(())
    }
}

/// Rebuild `catalog.sqlite` from scratch using `snapshots/*.meta` AND live `journal/*.loom-journal`
/// (RFC 0002 §4 & RFC 0003 §12). Must be called under `ExclusiveLock`.
#[derive(Debug, Default)]
pub struct RebuildReport {
    pub snapshots_restored: usize,
    pub pins_restored: usize,
    pub reserved_pins_replayed: usize,
    pub objects_restored: usize,
}

pub fn rebuild_catalog(paths: &StorePaths, _lock: &ExclusiveLock) -> Result<RebuildReport> {
    paths.ensure_layout()?;
    let tmp_db_path = paths
        .tmp_dir
        .join(format!("rebuild-{}.sqlite", uuid::Uuid::now_v7()));
    let mut cat = Catalog::open_writable(&tmp_db_path)?;

    let mut report = RebuildReport::default();
    let mut seen_objects: HashSet<(u8, [u8; 32])> = HashSet::new();

    // 1. Collect and verify all `snapshots/*.meta` files.
    let mut meta_files = Vec::new();
    if paths.snapshots_dir.exists() {
        for entry in fs::read_dir(&paths.snapshots_dir)? {
            let entry = entry?;
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("meta") {
                meta_files.push(p);
            }
        }
    }
    meta_files.sort();

    // Track live journals (both readable AND corrupt `.loom-journal` stems) so State 4 reserved
    // pins are NEVER unlocked even if a journal file itself was corrupted!
    let mut live_journal_stems: HashSet<String> = HashSet::new();
    let mut live_journals_by_snap: HashMap<String, Vec<crate::journal::SyncJournal>> =
        HashMap::new();
    for jp in list_journal_files(&paths.journal_dir)? {
        if let Some(stem) = jp.file_stem().and_then(|s| s.to_str()) {
            live_journal_stems.insert(stem.to_owned());
        }
        if let Ok(j) = read_journal_file(&jp) {
            live_journals_by_snap
                .entry(j.snapshot_id.clone())
                .or_default()
                .push(j);
        }
    }

    let blob_store = LooseBlobStore::open_readonly(paths.chunks_dir.clone(), paths.tmp_dir.clone());
    let mut checked_chunks: HashSet<[u8; 32]> = HashSet::new();

    let tx = cat
        .conn_mut()
        .transaction()
        .map_err(|e| LoomError::Catalog(e.to_string()))?;

    for meta_path in &meta_files {
        let export = read_meta_file(meta_path)?;
        let mut trees = Vec::new();
        let mut maps = Vec::new();
        for obj in &export.objects {
            if seen_objects.insert((obj.kind, obj.digest)) {
                report.objects_restored += 1;
            }
            match obj.kind {
                KIND_TREE => {
                    let t = Tree::decode(&obj.bytes)?;
                    trees.push((TreeDigest(obj.digest), t, obj.bytes.clone()));
                }
                KIND_CHUNK_MAP => {
                    let m = ChunkMap::decode(&obj.bytes)?;
                    // RFC 0002 §4: Verify every referenced chunk blob exists in BlobStore!
                    for c in &m.chunks {
                        if checked_chunks.insert(*c.chunk_digest.as_bytes())
                            && !blob_store.contains(c.chunk_digest)?
                        {
                            return Err(LoomError::BlobNotFound(c.chunk_digest.to_canonical()));
                        }
                    }
                    maps.push((MapDigest(obj.digest), m, obj.bytes.clone()));
                }
                other => {
                    return Err(LoomError::Wire(format!(
                        "unknown object kind {other} in {}",
                        meta_path.display()
                    )));
                }
            }
        }
        insert_objects_and_indexes_tx(&tx, &trees, &maps)?;

        let snap = SnapshotRow {
            snapshot_id: export.snapshot_id.clone(),
            root_tree_digest: export.root_tree_digest,
            origin: export.origin.clone(),
            created_at: export.created_at,
            logical_bytes: export.logical_bytes,
            recipe_digest: export.recipe_digest,
            source_summary: export.source_summary.clone(),
        };
        insert_snapshot_and_maps_tx(&tx, &snap, &export.snapshot_maps)?;
        report.snapshots_restored += 1;

        let mut inserted_reserved_ops: HashSet<String> = HashSet::new();
        for pin in &export.pins {
            if pin.state == PinState::Reserved {
                // Restore reserved pin whenever a live `.loom-journal` file (valid OR corrupt!)
                // still owns this `op_uuid`.
                let active_op = pin.op_uuid.as_deref().is_some_and(|op| {
                    live_journal_stems.contains(op)
                        || live_journals_by_snap
                            .get(export.snapshot_id.as_str())
                            .is_some_and(|js| js.iter().any(|j| j.op_uuid == op))
                });
                if !active_op {
                    continue;
                }
                if let Some(op) = &pin.op_uuid {
                    inserted_reserved_ops.insert(op.clone());
                }
                report.reserved_pins_replayed += 1;
            } else {
                report.pins_restored += 1;
            }
            insert_pin_tx(&tx, &export.snapshot_id, pin)?;
        }

        // Also replay any live journal reserved_tag not already present in `.meta`.
        if let Some(js) = live_journals_by_snap.get(export.snapshot_id.as_str()) {
            for j in js {
                if let Some(tag) = &j.reserved_tag
                    && !inserted_reserved_ops.contains(&j.op_uuid)
                {
                    let pin = MetaPin {
                        name: Some(tag.clone()),
                        state: PinState::Reserved,
                        op_uuid: Some(j.op_uuid.clone()),
                        pinned_at: j.created_at_unix,
                        reason: None,
                    };
                    insert_pin_tx(&tx, &export.snapshot_id, &pin)?;
                    report.reserved_pins_replayed += 1;
                }
            }
        }
    }

    tx.commit()
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
    drop(cat);

    // Checkpoint temporary DB to a single self-contained file and durably fsync it BEFORE touching
    // the existing catalog.sqlite or its sidecars!
    let tmp_wal = PathBuf::from(format!("{}-wal", tmp_db_path.display()));
    let tmp_shm = PathBuf::from(format!("{}-shm", tmp_db_path.display()));
    {
        let conn = Connection::open(&tmp_db_path).map_err(|e| LoomError::Catalog(e.to_string()))?;
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;");
    }
    let _ = fs::remove_file(&tmp_wal);
    let _ = fs::remove_file(&tmp_shm);
    {
        // On Windows, `FlushFileBuffers` (`sync_all`) requires `GENERIC_WRITE`.
        let f = OpenOptions::new().read(true).write(true).open(&tmp_db_path)?;
        sync_file_barrier(&f)?;
    }

    // Move existing catalog + sidecars aside only after tmp_db_path is fully durable, then swap in.
    let wal = PathBuf::from(format!("{}-wal", paths.catalog_path.display()));
    let shm = PathBuf::from(format!("{}-shm", paths.catalog_path.display()));
    let old_bak = paths
        .tmp_dir
        .join(format!("old-catalog-{}.sqlite", uuid::Uuid::now_v7()));
    let had_old = paths.catalog_path.exists();
    if had_old {
        fs::rename(&paths.catalog_path, &old_bak)?;
    }
    if let Err(e) = fs::rename(&tmp_db_path, &paths.catalog_path) {
        if had_old {
            let _ = fs::rename(&old_bak, &paths.catalog_path);
        }
        return Err(LoomError::Io(e));
    }
    let _ = fs::remove_file(&wal);
    let _ = fs::remove_file(&shm);
    if had_old {
        let _ = fs::remove_file(&old_bak);
    }
    sync_dir_barrier(&paths.root)?;
    Ok(report)
}

fn insert_objects_and_indexes_tx(
    tx: &rusqlite::Transaction<'_>,
    trees: &[(TreeDigest, Tree, Vec<u8>)],
    maps: &[(MapDigest, ChunkMap, Vec<u8>)],
) -> Result<()> {
    let mut obj_stmt = tx
        .prepare_cached("INSERT OR IGNORE INTO objects (kind, digest, bytes) VALUES (?1, ?2, ?3)")
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
    let mut edge_stmt = tx
        .prepare_cached(
            "INSERT OR IGNORE INTO tree_edges (parent_kind, parent_digest, entry_name, child_kind, child_digest)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
    let mut mc_stmt = tx
        .prepare_cached(
            "INSERT OR IGNORE INTO map_chunks (map_kind, map_digest, seq, chunk_digest, length)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
    let mut cmi_stmt = tx
        .prepare_cached(
            "INSERT OR IGNORE INTO chunk_map_index (file_digest, profile_id, map_kind, map_digest)
             VALUES (?1, ?2, ?3, ?4)",
        )
        .map_err(|e| LoomError::Catalog(e.to_string()))?;

    // Pass 1: Insert all Tree objects first.
    for (td, _, bytes) in trees {
        obj_stmt
            .execute(params![KIND_TREE, td.as_bytes().as_slice(), bytes.as_slice()])
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
    }
    // Pass 2: Insert all `tree_edges` (Dir = 1, File = 2, Symlink = 3 with NULL child_digest)
    // matching RFC 0002 §4.
    for (td, tree, _) in trees {
        for entry in &tree.entries {
            match &entry.kind {
                TreeEntryKind::Directory { tree_digest } => {
                    edge_stmt
                        .execute(params![
                            KIND_TREE,
                            td.as_bytes().as_slice(),
                            &entry.name,
                            1u8,
                            Some(tree_digest.as_bytes().as_slice())
                        ])
                        .map_err(|e| LoomError::Catalog(e.to_string()))?;
                }
                TreeEntryKind::File { file_digest, .. } => {
                    edge_stmt
                        .execute(params![
                            KIND_TREE,
                            td.as_bytes().as_slice(),
                            &entry.name,
                            2u8,
                            Some(file_digest.as_bytes().as_slice())
                        ])
                        .map_err(|e| LoomError::Catalog(e.to_string()))?;
                }
                TreeEntryKind::Symlink { .. } => {
                    edge_stmt
                        .execute(params![
                            KIND_TREE,
                            td.as_bytes().as_slice(),
                            &entry.name,
                            3u8,
                            Option::<&[u8]>::None
                        ])
                        .map_err(|e| LoomError::Catalog(e.to_string()))?;
                }
            }
        }
    }

    for (md, map, bytes) in maps {
        obj_stmt
            .execute(params![
                KIND_CHUNK_MAP,
                md.as_bytes().as_slice(),
                bytes.as_slice()
            ])
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        cmi_stmt
            .execute(params![
                map.file_digest.as_bytes().as_slice(),
                map.profile_id,
                KIND_CHUNK_MAP,
                md.as_bytes().as_slice()
            ])
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
        for (seq, chunk) in map.chunks.iter().enumerate() {
            mc_stmt
                .execute(params![
                    KIND_CHUNK_MAP,
                    md.as_bytes().as_slice(),
                    seq as i64,
                    chunk.chunk_digest.as_bytes().as_slice(),
                    chunk.length as i64
                ])
                .map_err(|e| LoomError::Catalog(e.to_string()))?;
        }
    }
    Ok(())
}

fn insert_snapshot_and_maps_tx(
    tx: &rusqlite::Transaction<'_>,
    snap: &SnapshotRow,
    snapshot_maps: &[(FileDigest, MapDigest)],
) -> Result<()> {
    tx.execute(
        "INSERT OR REPLACE INTO snapshots
         (snapshot_id, root_tree_kind, root_tree_digest, origin, created_at, logical_bytes, recipe_digest, source_summary)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            snap.snapshot_id.as_str(),
            KIND_TREE,
            snap.root_tree_digest.as_bytes().as_slice(),
            &snap.origin,
            snap.created_at,
            snap.logical_bytes as i64,
            snap.recipe_digest.as_ref().map(|d| d.as_slice()),
            snap.source_summary.as_deref(),
        ],
    )
    .map_err(|e| LoomError::Catalog(e.to_string()))?;

    let mut sm_stmt = tx
        .prepare_cached(
            "INSERT OR REPLACE INTO snapshot_maps (snapshot_id, file_digest, map_kind, map_digest)
             VALUES (?1, ?2, ?3, ?4)",
        )
        .map_err(|e| LoomError::Catalog(e.to_string()))?;
    for (fd, md) in snapshot_maps {
        sm_stmt
            .execute(params![
                snap.snapshot_id.as_str(),
                fd.as_bytes().as_slice(),
                KIND_CHUNK_MAP,
                md.as_bytes().as_slice()
            ])
            .map_err(|e| LoomError::Catalog(e.to_string()))?;
    }
    Ok(())
}

fn insert_pin_tx(
    tx: &rusqlite::Transaction<'_>,
    snapshot_id: &SnapshotId,
    pin: &MetaPin,
) -> Result<()> {
    tx.execute(
        "INSERT INTO pins (snapshot_id, name, state, op_uuid, pinned_at, reason) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            snapshot_id.as_str(),
            pin.name.as_deref(),
            pin.state.as_str(),
            pin.op_uuid.as_deref(),
            pin.pinned_at,
            pin.reason.as_deref()
        ],
    )
    .map_err(|e| {
        if let rusqlite::Error::SqliteFailure(err, _) = &e
            && err.code == rusqlite::ErrorCode::ConstraintViolation
            && let Some(name) = &pin.name
        {
            return LoomError::PinAlreadyExists { name: name.clone() };
        }
        LoomError::Catalog(e.to_string())
    })?;
    Ok(())
}

fn escape_sqlite_uri_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let normalized = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!("//{}", unc.replace('\\', "/"))
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        stripped.replace('\\', "/")
    } else {
        raw.replace('\\', "/")
    };
    let mut out = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3F"),
            '#' => out.push_str("%23"),
            other => out.push(other),
        }
    }
    out
}

fn vec_to_32(v: Vec<u8>, field: &'static str) -> Result<[u8; 32]> {
    v.try_into().map_err(|bad: Vec<u8>| {
        LoomError::Catalog(format!(
            "corrupt 32-byte digest in `{field}` (len {})",
            bad.len()
        ))
    })
}

fn sql_vec_to_32(v: Vec<u8>, col: usize) -> rusqlite::Result<[u8; 32]> {
    v.try_into().map_err(|bad: Vec<u8>| {
        rusqlite::Error::FromSqlConversionFailure(
            col,
            rusqlite::types::Type::Blob,
            format!("expected 32-byte digest, got {} bytes", bad.len()).into(),
        )
    })
}

fn row_to_snapshot(r: &rusqlite::Row<'_>) -> rusqlite::Result<SnapshotRow> {
    let sid_str: String = r.get(0)?;
    let root_bytes: Vec<u8> = r.get(1)?;
    let origin: String = r.get(2)?;
    let created_at: i64 = r.get(3)?;
    let logical_bytes: i64 = r.get(4)?;
    let recipe_bytes: Option<Vec<u8>> = r.get(5)?;
    let source_summary: Option<String> = r.get(6)?;
    let snapshot_id = SnapshotId::parse(&sid_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, e.to_string().into())
    })?;
    let root_tree_digest = TreeDigest(sql_vec_to_32(root_bytes, 1)?);
    let recipe_digest = match recipe_bytes {
        Some(b) => Some(sql_vec_to_32(b, 5)?),
        None => None,
    };
    Ok(SnapshotRow {
        snapshot_id,
        root_tree_digest,
        origin,
        created_at,
        logical_bytes: logical_bytes as u64,
        recipe_digest,
        source_summary,
    })
}

fn row_to_pin(r: &rusqlite::Row<'_>) -> rusqlite::Result<PinRow> {
    let pin_id: i64 = r.get(0)?;
    let sid_str: String = r.get(1)?;
    let name: Option<String> = r.get(2)?;
    let state_str: String = r.get(3)?;
    let op_uuid: Option<String> = r.get(4)?;
    let pinned_at: i64 = r.get(5)?;
    let reason: Option<String> = r.get(6)?;
    let snapshot_id = SnapshotId::parse(&sid_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, e.to_string().into())
    })?;
    let state = PinState::parse(&state_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, e.to_string().into())
    })?;
    Ok(PinRow {
        pin_id,
        snapshot_id,
        name,
        state,
        op_uuid,
        pinned_at,
        reason,
    })
}

const SCHEMA_DDL: &str = "
CREATE TABLE objects (
    kind   INTEGER NOT NULL CHECK (kind IN (1, 2)),
    digest BLOB    NOT NULL CHECK (length(digest) = 32),
    bytes  BLOB    NOT NULL,
    PRIMARY KEY (kind, digest)
);

CREATE TABLE tree_edges (
    parent_kind   INTEGER NOT NULL CHECK (parent_kind = 1),
    parent_digest BLOB    NOT NULL CHECK (length(parent_digest) = 32),
    entry_name    TEXT    NOT NULL,
    child_kind    INTEGER NOT NULL CHECK (child_kind IN (1, 2, 3)),
    child_digest  BLOB    CHECK ((child_kind IN (1, 2) AND length(child_digest) = 32) OR (child_kind = 3 AND child_digest IS NULL)),
    PRIMARY KEY (parent_kind, parent_digest, entry_name),
    FOREIGN KEY (parent_kind, parent_digest) REFERENCES objects(kind, digest) ON DELETE CASCADE
);
CREATE INDEX idx_tree_edges_child ON tree_edges (child_kind, child_digest);

CREATE TABLE map_chunks (
    map_kind     INTEGER NOT NULL CHECK (map_kind = 2),
    map_digest   BLOB    NOT NULL CHECK (length(map_digest) = 32),
    seq          INTEGER NOT NULL,
    chunk_digest BLOB    NOT NULL CHECK (length(chunk_digest) = 32),
    length       INTEGER NOT NULL CHECK (length > 0),
    PRIMARY KEY (map_kind, map_digest, seq),
    FOREIGN KEY (map_kind, map_digest) REFERENCES objects(kind, digest) ON DELETE CASCADE
);
CREATE INDEX idx_map_chunks_chunk ON map_chunks (chunk_digest);

CREATE TABLE chunk_map_index (
    file_digest BLOB    NOT NULL CHECK (length(file_digest) = 32),
    profile_id  INTEGER NOT NULL CHECK (profile_id > 0),
    map_kind    INTEGER NOT NULL CHECK (map_kind = 2),
    map_digest  BLOB    NOT NULL CHECK (length(map_digest) = 32),
    PRIMARY KEY (file_digest, profile_id),
    FOREIGN KEY (map_kind, map_digest) REFERENCES objects(kind, digest) ON DELETE CASCADE
);
CREATE INDEX idx_chunk_map_index_map ON chunk_map_index (map_digest);

CREATE TABLE snapshots (
    snapshot_id      TEXT    PRIMARY KEY,
    root_tree_kind   INTEGER NOT NULL CHECK (root_tree_kind = 1),
    root_tree_digest BLOB    NOT NULL CHECK (length(root_tree_digest) = 32),
    origin           TEXT    NOT NULL CHECK (origin IN ('local_ingest', 'local_sync', 'remote_recipe')),
    created_at       INTEGER NOT NULL,
    logical_bytes    INTEGER NOT NULL,
    recipe_digest    BLOB    CHECK (recipe_digest IS NULL OR length(recipe_digest) = 32),
    source_summary   TEXT,
    FOREIGN KEY (root_tree_kind, root_tree_digest) REFERENCES objects(kind, digest)
);
CREATE INDEX idx_snapshots_root ON snapshots (root_tree_digest);

CREATE TABLE snapshot_maps (
    snapshot_id TEXT    NOT NULL REFERENCES snapshots(snapshot_id) ON DELETE CASCADE,
    file_digest BLOB    NOT NULL CHECK (length(file_digest) = 32),
    map_kind    INTEGER NOT NULL CHECK (map_kind = 2),
    map_digest  BLOB    NOT NULL CHECK (length(map_digest) = 32),
    PRIMARY KEY (snapshot_id, file_digest),
    FOREIGN KEY (map_kind, map_digest) REFERENCES objects(kind, digest)
);
CREATE INDEX idx_snapshot_maps_map ON snapshot_maps (map_digest);

CREATE TABLE pins (
    pin_id      INTEGER PRIMARY KEY AUTOINCREMENT,
    snapshot_id TEXT    NOT NULL REFERENCES snapshots(snapshot_id) ON DELETE CASCADE,
    name        TEXT    UNIQUE,
    state       TEXT    NOT NULL CHECK (state IN ('reserved', 'active')),
    op_uuid     TEXT,
    pinned_at   INTEGER NOT NULL,
    reason      TEXT
);
CREATE INDEX idx_pins_snapshot ON pins (snapshot_id);
CREATE INDEX idx_pins_op_uuid  ON pins (op_uuid);

CREATE TABLE lockfile_roots (
    lockfile_path TEXT    NOT NULL,
    artifact_name TEXT    NOT NULL,
    snapshot_id   TEXT    NOT NULL REFERENCES snapshots(snapshot_id) ON DELETE CASCADE,
    tree_kind     INTEGER NOT NULL CHECK (tree_kind = 1),
    tree_digest   BLOB    NOT NULL CHECK (length(tree_digest) = 32),
    recipe_digest BLOB    NOT NULL CHECK (length(recipe_digest) = 32),
    last_seen_at  INTEGER NOT NULL,
    volume_root   TEXT,
    PRIMARY KEY (lockfile_path, artifact_name),
    FOREIGN KEY (tree_kind, tree_digest) REFERENCES objects(kind, digest)
);
CREATE INDEX idx_lockfile_roots_snapshot ON lockfile_roots (snapshot_id);

CREATE TABLE usage (
    snapshot_id      TEXT    PRIMARY KEY REFERENCES snapshots(snapshot_id) ON DELETE CASCADE,
    last_used_at     INTEGER NOT NULL,
    use_count        INTEGER NOT NULL DEFAULT 0,
    decayed_freq     REAL    NOT NULL DEFAULT 0.0,
    acquisition_cost REAL    NOT NULL DEFAULT 1.0
);
";
