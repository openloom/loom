use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::error::{LoomError, Result};
use crate::fs_meta::{DirIdentity, sync_dir_barrier, sync_file_barrier};

pub const JOURNAL_EXT: &str = "loom-journal";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalPhase {
    Preparing,
    Staging,
    Staged,
    OrigMovedToBackup,
    Swapped,
    Finalized,
    CleaningBackup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwapStrategy {
    AtomicExchange,
    TwoRenamePosix,
    TwoRenameWindows,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncJournal {
    pub schema_version: u32,
    pub op_uuid: String,
    pub phase: JournalPhase,
    pub swap_strategy: SwapStrategy,
    pub target_path: PathBuf,
    pub parent_path: PathBuf,
    pub stage_name: String,
    pub backup_name: String,
    pub parent_identity: DirIdentity,
    pub source_identity: DirIdentity,
    pub stage_identity: Option<DirIdentity>,
    pub snapshot_id: String,
    pub root_tree_digest: String,
    pub reserved_tag: Option<String>,
    pub allow_lossy_metadata: bool,
    pub created_at_unix: i64,
}

impl SyncJournal {
    pub fn encode_framed(&self) -> Result<Vec<u8>> {
        let body = serde_json::to_vec_pretty(self)
            .map_err(|e| LoomError::Wire(format!("failed to serialize journal: {e}")))?;
        let digest = blake3::hash(&body);
        let header = format!("blake3:{}\n", digest.to_hex());
        let mut out = Vec::with_capacity(header.len() + body.len());
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(&body);
        Ok(out)
    }

    pub fn decode_framed(bytes: &[u8]) -> Result<Self> {
        let Some(nl) = bytes.iter().position(|&b| b == b'\n') else {
            return Err(LoomError::Wire("journal missing integrity header line".to_owned()));
        };
        let header_str = std::str::from_utf8(&bytes[..nl])
            .map_err(|_| LoomError::Wire("journal header is not valid UTF-8".to_owned()))?;
        let expected_hex = header_str
            .strip_prefix("blake3:")
            .ok_or_else(|| LoomError::Wire(format!("invalid journal header `{header_str}`")))?;
        let body = &bytes[nl + 1..];
        let actual_hex = blake3::hash(body).to_hex().to_string();
        if actual_hex != expected_hex {
            return Err(LoomError::DigestMismatch {
                kind: "sync recovery journal",
                expected: format!("blake3:{expected_hex}"),
                actual: format!("blake3:{actual_hex}"),
            });
        }
        let parsed: Self = serde_json::from_slice(body)
            .map_err(|e| LoomError::Wire(format!("invalid journal JSON body: {e}")))?;
        if parsed.schema_version != 1 {
            return Err(LoomError::Wire(format!(
                "unsupported journal schema_version {}",
                parsed.schema_version
            )));
        }
        Ok(parsed)
    }

    pub fn stage_path(&self) -> PathBuf {
        self.parent_path.join(&self.stage_name)
    }

    pub fn backup_path(&self) -> PathBuf {
        self.parent_path.join(&self.backup_name)
    }
}

pub fn validate_op_uuid(op_uuid: &str) -> Result<()> {
    uuid::Uuid::parse_str(op_uuid).map_err(|_| LoomError::InvalidIdentifier {
        value: op_uuid.to_owned(),
        reason: "operation UUID must be a valid canonical UUID".to_owned(),
    })?;
    Ok(())
}

pub fn journal_file_path(journal_dir: &Path, op_uuid: &str) -> Result<PathBuf> {
    validate_op_uuid(op_uuid)?;
    Ok(journal_dir.join(format!("{op_uuid}.{JOURNAL_EXT}")))
}

pub fn write_journal_atomic(
    tmp_dir: &Path,
    journal_dir: &Path,
    journal: &SyncJournal,
) -> Result<PathBuf> {
    let final_path = journal_file_path(journal_dir, &journal.op_uuid)?;
    fs::create_dir_all(tmp_dir)?;
    fs::create_dir_all(journal_dir)?;
    let encoded = journal.encode_framed()?;
    let mut tmp = NamedTempFile::new_in(tmp_dir)?;
    tmp.write_all(&encoded)?;
    sync_file_barrier(tmp.as_file())?;
    tmp.persist(&final_path).map_err(|e| LoomError::Io(e.error))?;
    sync_dir_barrier(journal_dir)?;
    Ok(final_path)
}

pub fn remove_journal(journal_dir: &Path, op_uuid: &str) -> Result<()> {
    let path = journal_file_path(journal_dir, op_uuid)?;
    match fs::remove_file(&path) {
        Ok(()) => {
            sync_dir_barrier(journal_dir)?;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(LoomError::Io(e)),
    }
}

/// List all `*.loom-journal` paths currently present in `journal_dir`.
pub fn list_journal_files(journal_dir: &Path) -> Result<Vec<PathBuf>> {
    if !journal_dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(journal_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some(JOURNAL_EXT) {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

pub fn read_journal_file(path: &Path) -> Result<SyncJournal> {
    let bytes = fs::read(path)?;
    SyncJournal::decode_framed(&bytes)
}
