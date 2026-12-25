use std::fs;
use std::io::Write;
use std::path::Path;

use tempfile::NamedTempFile;

use crate::error::{LoomError, Result};
use crate::fs_meta::{sync_dir_barrier, sync_file_barrier};
use crate::wire::{FileDigest, MapDigest, SnapshotId, TreeDigest};

pub const META_MAGIC: [u8; 4] = *b"LMTA";
pub const META_VERSION_V1: u8 = 1;
pub const META_VERSION_V2: u8 = 2;
pub const MAX_PIN_REASON_BYTES: usize = 512;

/// Validate and normalize an optional human pin reason (RFC 0006 §5):
/// trims whitespace, rejects empty strings, rejects > 512 UTF-8 bytes, and rejects control chars.
pub fn validate_pin_reason(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(LoomError::InvalidIdentifier {
            value: raw.to_owned(),
            reason: "pin reason must not be empty or whitespace-only".to_owned(),
        });
    }
    if trimmed.len() > MAX_PIN_REASON_BYTES {
        let preview: String = trimmed.chars().take(32).collect();
        return Err(LoomError::InvalidIdentifier {
            value: format!("{preview}..."),
            reason: format!(
                "pin reason exceeds maximum length of {MAX_PIN_REASON_BYTES} bytes (got {})",
                trimmed.len()
            ),
        });
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(LoomError::InvalidIdentifier {
            value: trimmed.to_owned(),
            reason: "pin reason must not contain control characters or newlines".to_owned(),
        });
    }
    Ok(trimmed.to_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinState {
    Reserved,
    Active,
}

impl PinState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reserved => "reserved",
            Self::Active => "active",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "reserved" => Ok(Self::Reserved),
            "active" => Ok(Self::Active),
            other => Err(LoomError::Wire(format!("invalid pin state `{other}`"))),
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Self::Reserved => 1,
            Self::Active => 2,
        }
    }

    fn from_u8(b: u8) -> Result<Self> {
        match b {
            1 => Ok(Self::Reserved),
            2 => Ok(Self::Active),
            other => Err(LoomError::Wire(format!("invalid .meta pin state {other}"))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetaPin {
    pub name: Option<String>,
    pub state: PinState,
    pub op_uuid: Option<String>,
    pub pinned_at: i64,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetaObject {
    pub kind: u8,
    pub digest: [u8; 32],
    pub bytes: Vec<u8>,
}

/// Self-contained checksummed `snapshots/<snapshot_id>.meta` disaster-recovery export (RFC 0002 §4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotMetaExport {
    pub generation: u64,
    pub snapshot_id: SnapshotId,
    pub root_tree_digest: TreeDigest,
    pub origin: String,
    pub created_at: i64,
    pub logical_bytes: u64,
    pub recipe_digest: Option<[u8; 32]>,
    pub source_summary: Option<String>,
    pub pins: Vec<MetaPin>,
    pub snapshot_maps: Vec<(FileDigest, MapDigest)>,
    pub objects: Vec<MetaObject>,
}

impl SnapshotMetaExport {
    pub fn encode(&self) -> Result<Vec<u8>> {
        // Selective v1/v2 encoding (RFC 0006 §5): write v1 whenever no pin carries a reason
        // so untouched snapshots remain readable by v1 decoders, and v2 when any reason is present.
        let use_v2 = self.pins.iter().any(|p| p.reason.is_some());
        let version = if use_v2 {
            META_VERSION_V2
        } else {
            META_VERSION_V1
        };

        let mut buf = Vec::with_capacity(256 + self.objects.len() * 128);
        buf.extend_from_slice(&META_MAGIC);
        buf.push(version);
        buf.extend_from_slice(&self.generation.to_le_bytes());
        write_str(&mut buf, self.snapshot_id.as_str())?;
        buf.extend_from_slice(self.root_tree_digest.as_bytes());
        write_str(&mut buf, &self.origin)?;
        buf.extend_from_slice(&self.created_at.to_le_bytes());
        buf.extend_from_slice(&self.logical_bytes.to_le_bytes());

        match &self.recipe_digest {
            Some(d) => {
                buf.push(1);
                buf.extend_from_slice(d);
            }
            None => buf.push(0),
        }
        write_opt_str(&mut buf, self.source_summary.as_deref())?;

        let pin_count = u32::try_from(self.pins.len())
            .map_err(|_| LoomError::Wire(".meta pin count exceeds u32".to_owned()))?;
        buf.extend_from_slice(&pin_count.to_le_bytes());
        for p in &self.pins {
            write_opt_str(&mut buf, p.name.as_deref())?;
            buf.push(p.state.to_u8());
            write_opt_str(&mut buf, p.op_uuid.as_deref())?;
            buf.extend_from_slice(&p.pinned_at.to_le_bytes());
            if use_v2 {
                write_opt_str(&mut buf, p.reason.as_deref())?;
            }
        }

        let map_count = u32::try_from(self.snapshot_maps.len())
            .map_err(|_| LoomError::Wire(".meta map count exceeds u32".to_owned()))?;
        buf.extend_from_slice(&map_count.to_le_bytes());
        for (fd, md) in &self.snapshot_maps {
            buf.extend_from_slice(fd.as_bytes());
            buf.extend_from_slice(md.as_bytes());
        }

        let obj_count = u32::try_from(self.objects.len())
            .map_err(|_| LoomError::Wire(".meta object count exceeds u32".to_owned()))?;
        buf.extend_from_slice(&obj_count.to_le_bytes());
        for obj in &self.objects {
            buf.push(obj.kind);
            buf.extend_from_slice(&obj.digest);
            let len = u32::try_from(obj.bytes.len())
                .map_err(|_| LoomError::Wire(".meta object length exceeds u32".to_owned()))?;
            buf.extend_from_slice(&len.to_le_bytes());
            buf.extend_from_slice(&obj.bytes);
        }

        // Trailing 32-byte BLAKE3 checksum covering all preceding bytes.
        let checksum = blake3::hash(&buf);
        buf.extend_from_slice(checksum.as_bytes());
        Ok(buf)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 37 {
            return Err(LoomError::Wire(".meta file truncated".to_owned()));
        }
        let (body, trailer) = bytes.split_at(bytes.len() - 32);
        let actual = *blake3::hash(body).as_bytes();
        if actual.as_slice() != trailer {
            return Err(LoomError::DigestMismatch {
                kind: "snapshot .meta export",
                expected: crate::wire::encode_hex(trailer),
                actual: crate::wire::encode_hex(&actual),
            });
        }

        let mut cur = Reader::new(body);
        if cur.take(4)? != META_MAGIC {
            return Err(LoomError::Wire("invalid .meta magic".to_owned()));
        }
        let ver = cur.read_u8()?;
        if ver != META_VERSION_V1 && ver != META_VERSION_V2 {
            return Err(LoomError::Wire(format!("unsupported .meta version {ver}")));
        }
        let generation = cur.read_u64()?;
        let snapshot_id = SnapshotId::parse(&cur.read_str()?)?;
        let root_tree_digest = TreeDigest(cur.read_32()?);
        let origin = cur.read_str()?;
        let created_at = cur.read_i64()?;
        let logical_bytes = cur.read_u64()?;
        let recipe_digest = match cur.read_u8()? {
            0 => None,
            1 => Some(cur.read_32()?),
            other => {
                return Err(LoomError::Wire(format!(
                    "invalid .meta recipe_digest tag {other}"
                )));
            }
        };
        let source_summary = cur.read_opt_str()?;

        let pin_count = cur.read_u32()? as usize;
        let mut pins = Vec::with_capacity(pin_count.min(1024));
        for _ in 0..pin_count {
            let name = cur.read_opt_str()?;
            let state = PinState::from_u8(cur.read_u8()?)?;
            let op_uuid = cur.read_opt_str()?;
            let pinned_at = cur.read_i64()?;
            let reason = if ver >= META_VERSION_V2 {
                cur.read_opt_str()?
            } else {
                None
            };
            pins.push(MetaPin {
                name,
                state,
                op_uuid,
                pinned_at,
                reason,
            });
        }

        let map_count = cur.read_u32()? as usize;
        let mut snapshot_maps = Vec::with_capacity(map_count.min(4096));
        for _ in 0..map_count {
            let fd = FileDigest(cur.read_32()?);
            let md = MapDigest(cur.read_32()?);
            snapshot_maps.push((fd, md));
        }

        let obj_count = cur.read_u32()? as usize;
        let mut objects = Vec::with_capacity(obj_count.min(4096));
        for _ in 0..obj_count {
            let kind = cur.read_u8()?;
            let digest = cur.read_32()?;
            let len = cur.read_u32()? as usize;
            let obj_bytes = cur.take(len)?.to_vec();
            let actual_obj = *blake3::hash(&obj_bytes).as_bytes();
            if actual_obj != digest {
                return Err(LoomError::DigestMismatch {
                    kind: ".meta embedded object",
                    expected: crate::wire::encode_hex(&digest),
                    actual: crate::wire::encode_hex(&actual_obj),
                });
            }
            objects.push(MetaObject {
                kind,
                digest,
                bytes: obj_bytes,
            });
        }

        if cur.remaining() != 0 {
            return Err(LoomError::Wire(format!(
                "trailing {} byte(s) in .meta file",
                cur.remaining()
            )));
        }

        Ok(Self {
            generation,
            snapshot_id,
            root_tree_digest,
            origin,
            created_at,
            logical_bytes,
            recipe_digest,
            source_summary,
            pins,
            snapshot_maps,
            objects,
        })
    }
}

pub fn write_meta_atomic(
    tmp_dir: &Path,
    snapshots_dir: &Path,
    export: &SnapshotMetaExport,
) -> Result<()> {
    fs::create_dir_all(tmp_dir)?;
    fs::create_dir_all(snapshots_dir)?;
    let encoded = export.encode()?;
    let mut tmp = NamedTempFile::new_in(tmp_dir)?;
    tmp.write_all(&encoded)?;
    sync_file_barrier(tmp.as_file())?;
    let final_path = snapshots_dir.join(format!("{}.meta", export.snapshot_id));
    tmp.persist(&final_path).map_err(|e| LoomError::Io(e.error))?;
    sync_dir_barrier(snapshots_dir)?;
    Ok(())
}

pub fn read_meta_file(path: &Path) -> Result<SnapshotMetaExport> {
    let bytes = fs::read(path)?;
    SnapshotMetaExport::decode(&bytes)
}

pub fn remove_meta_file(snapshots_dir: &Path, snapshot_id: &SnapshotId) -> Result<()> {
    let path = snapshots_dir.join(format!("{snapshot_id}.meta"));
    match fs::remove_file(&path) {
        Ok(()) => {
            sync_dir_barrier(snapshots_dir)?;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(LoomError::Io(e)),
    }
}

fn write_str(buf: &mut Vec<u8>, s: &str) -> Result<()> {
    let len = u32::try_from(s.len())
        .map_err(|_| LoomError::Wire(".meta string exceeds u32".to_owned()))?;
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
    Ok(())
}

fn write_opt_str(buf: &mut Vec<u8>, s: Option<&str>) -> Result<()> {
    match s {
        Some(val) => {
            buf.push(1);
            write_str(buf, val)
        }
        None => {
            buf.push(0);
            Ok(())
        }
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| LoomError::Wire(".meta offset overflow".to_owned()))?;
        if end > self.buf.len() {
            return Err(LoomError::Wire(".meta unexpected EOF".to_owned()));
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn read_u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn read_u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn read_u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn read_i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn read_32(&mut self) -> Result<[u8; 32]> {
        Ok(self.take(32)?.try_into().unwrap())
    }

    fn read_str(&mut self) -> Result<String> {
        let len = self.read_u32()? as usize;
        let slice = self.take(len)?;
        std::str::from_utf8(slice)
            .map(str::to_owned)
            .map_err(|e| LoomError::Wire(format!(".meta invalid UTF-8: {e}")))
    }

    fn read_opt_str(&mut self) -> Result<Option<String>> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_str()?)),
            other => Err(LoomError::Wire(format!(".meta invalid opt tag {other}"))),
        }
    }
}
