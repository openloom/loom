use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use unicode_normalization::UnicodeNormalization;

use crate::error::{LoomError, Result};

pub const WIRE_MAGIC: [u8; 4] = *b"LOOM";
pub const WIRE_VERSION_V1: u8 = 1;
pub const KIND_TREE: u8 = 1;
pub const KIND_CHUNK_MAP: u8 = 2;

pub const ENTRY_TAG_DIR: u8 = 1;
pub const ENTRY_TAG_FILE: u8 = 2;
pub const ENTRY_TAG_SYMLINK: u8 = 3;

pub const PROFILE_FASTCDC_V2020_BASELINE: u32 = 1;

pub const MAX_OBJECT_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_TREE_DEPTH: usize = 512;
pub const MAX_SYMLINK_HOPS: usize = 40;
pub const MAX_PATH_BYTES: usize = 4096;

pub const EMPTY_BLAKE3_BYTES: [u8; 32] = [
    0xaf, 0x13, 0x49, 0xb9, 0xf5, 0xf9, 0xa1, 0xa6, 0xa0, 0x40, 0x4d, 0xea, 0x36, 0xdc, 0xc9, 0x49,
    0x9b, 0xcb, 0x25, 0xc9, 0xad, 0xc1, 0x12, 0xb7, 0xcc, 0x9a, 0x93, 0xca, 0xe4, 0x1f, 0x32, 0x62,
];

macro_rules! define_digest_type {
    ($name:ident) => {
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(pub [u8; 32]);

        impl $name {
            pub const fn from_bytes(bytes: [u8; 32]) -> Self {
                Self(bytes)
            }

            pub const fn as_bytes(&self) -> &[u8; 32] {
                &self.0
            }

            pub fn to_hex(&self) -> String {
                encode_hex(&self.0)
            }

            pub fn to_canonical(&self) -> String {
                format!("blake3:{}", self.to_hex())
            }

            pub fn parse_canonical(s: &str) -> Result<Self> {
                let hex = s.strip_prefix("blake3:").ok_or_else(|| {
                    LoomError::Wire(format!("expected `blake3:<64-hex>` digest, got `{s}`"))
                })?;
                if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                    return Err(LoomError::Wire(format!(
                        "invalid canonical lowercase hex digest `{s}`"
                    )));
                }
                Ok(Self(decode_hex_32(hex)?))
            }

            pub fn parse_flexible(s: &str) -> Result<Self> {
                let hex = s
                    .strip_prefix("blake3:")
                    .or_else(|| s.strip_prefix("b3:"))
                    .unwrap_or(s);
                if hex.len() != 64 {
                    return Err(LoomError::Wire(format!(
                        "expected 64 hex characters in digest `{s}`"
                    )));
                }
                Ok(Self(decode_hex_32(&hex.to_ascii_lowercase())?))
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "blake3:{}", self.to_hex())
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}(blake3:{})", stringify!($name), self.to_hex())
            }
        }
    };
}

define_digest_type!(FileDigest);
define_digest_type!(ChunkDigest);
define_digest_type!(TreeDigest);
define_digest_type!(MapDigest);

impl FileDigest {
    pub const EMPTY: Self = Self(EMPTY_BLAKE3_BYTES);

    pub fn of_bytes(bytes: &[u8]) -> Self {
        Self(*blake3::hash(bytes).as_bytes())
    }
}

impl ChunkDigest {
    pub fn of_bytes(bytes: &[u8]) -> Self {
        Self(*blake3::hash(bytes).as_bytes())
    }

    pub const fn as_file_digest(self) -> FileDigest {
        FileDigest(self.0)
    }
}

pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn decode_hex_32(hex: &str) -> Result<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return Err(LoomError::Wire(format!(
            "expected 64 hex chars, got {}",
            bytes.len()
        )));
    }
    let mut out = [0u8; 32];
    let (pairs, _) = bytes.as_chunks::<2>();
    for (i, pair) in pairs.iter().enumerate() {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(LoomError::Wire(format!("invalid hex byte 0x{b:02x}"))),
    }
}

/// Canonical `snap_<26-UPPERCASE-ULID>` snapshot identifier.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
pub struct SnapshotId(String);

impl SnapshotId {
    pub fn generate() -> Self {
        let id = ulid::Ulid::generate().to_string();
        debug_assert_eq!(id.len(), 26);
        Self(format!("snap_{id}"))
    }

    pub fn parse(s: &str) -> Result<Self> {
        let rest = s.strip_prefix("snap_").ok_or_else(|| {
            LoomError::InvalidIdentifier {
                value: s.to_owned(),
                reason: "snapshot ID must start with `snap_`".to_owned(),
            }
        })?;
        if rest.len() != 26 || !rest.bytes().all(is_crockford_base32_upper) {
            return Err(LoomError::InvalidIdentifier {
                value: s.to_owned(),
                reason: "snapshot ID must match `^snap_[0-9A-HJKMNP-TV-Z]{26}$`".to_owned(),
            });
        }
        Ok(Self(s.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SnapshotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for SnapshotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SnapshotId({})", self.0)
    }
}

fn is_crockford_base32_upper(b: u8) -> bool {
    matches!(
        b,
        b'0'..=b'9' | b'A'..=b'H' | b'J'..=b'K' | b'M'..=b'N' | b'P'..=b'T' | b'V'..=b'Z'
    )
}

/// Unified RFC 0001 identifier validation for pin/tag names and `loom.toml` artifact names.
pub fn validate_identifier(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return Err(LoomError::InvalidIdentifier {
            value: name.to_owned(),
            reason: "identifier length must be between 1 and 128 ASCII characters".to_owned(),
        });
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(LoomError::InvalidIdentifier {
            value: name.to_owned(),
            reason: "identifier must start with an ASCII alphanumeric character".to_owned(),
        });
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(LoomError::InvalidIdentifier {
            value: name.to_owned(),
            reason: "identifier may only contain ASCII alphanumerics, `.`, `_`, or `-`".to_owned(),
        });
    }
    if bytes.len() == 64 && bytes.iter().all(|b| b.is_ascii_hexdigit()) {
        return Err(LoomError::InvalidIdentifier {
            value: name.to_owned(),
            reason: "identifier must not be a 64-character hexadecimal digest".to_owned(),
        });
    }
    if matches!(name, "blake3" | "b3" | "pin" | "lock") {
        return Err(LoomError::InvalidIdentifier {
            value: name.to_owned(),
            reason: format!("`{name}` is a reserved namespace prefix"),
        });
    }
    if name.starts_with("snap_") {
        return Err(LoomError::InvalidIdentifier {
            value: name.to_owned(),
            reason: "identifiers starting with `snap_` are reserved for snapshot IDs".to_owned(),
        });
    }
    Ok(())
}

/// Frozen RFC 0001 executable-bit extraction rule (`mode & 0o100 != 0`, matching Git).
pub const fn mode_is_executable(unix_mode: u32) -> bool {
    (unix_mode & 0o100) != 0
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefTarget {
    /// Explicit `pin:<name>`
    Pin(String),
    /// Explicit `lock:<name>`
    Lock(String),
    /// Explicit `blake3:<hex>` or `b3:<hex>` (full 64-hex or >=8-hex prefix, lowercased)
    DigestPrefix(String),
    /// Explicit `snap_<26-UPPERCASE-ULID>`
    Snapshot(SnapshotId),
    /// Unprefixed reference (could be a pin name, lockfile artifact name, or bare hex digest/prefix)
    Unprefixed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRef {
    pub target: RefTarget,
    /// Normalized subpath segments (`[]` means root tree).
    pub subpath: Vec<String>,
}

/// Prefix-aware `<ref>[:<subpath>]` parser per RFC 0001 §2.
pub fn parse_ref(input: &str) -> Result<ParsedRef> {
    if input.is_empty() {
        return Err(LoomError::InvalidRef {
            input: input.to_owned(),
            reason: "reference cannot be empty".to_owned(),
        });
    }

    let (target, raw_subpath) = if let Some(rest) = input
        .strip_prefix("blake3:")
        .or_else(|| input.strip_prefix("b3:"))
    {
        let (hex_part, sub) = split_optional_subpath(rest);
        let lower = validate_hex_ref(input, hex_part)?;
        (RefTarget::DigestPrefix(lower), sub)
    } else if let Some(rest) = input.strip_prefix("pin:") {
        let (name_part, sub) = split_optional_subpath(rest);
        validate_identifier(name_part).map_err(|e| LoomError::InvalidRef {
            input: input.to_owned(),
            reason: e.to_string(),
        })?;
        (RefTarget::Pin(name_part.to_owned()), sub)
    } else if let Some(rest) = input.strip_prefix("lock:") {
        let (name_part, sub) = split_optional_subpath(rest);
        validate_identifier(name_part).map_err(|e| LoomError::InvalidRef {
            input: input.to_owned(),
            reason: e.to_string(),
        })?;
        (RefTarget::Lock(name_part.to_owned()), sub)
    } else {
        let (ref_part, sub) = split_optional_subpath(input);
        if ref_part.is_empty() {
            return Err(LoomError::InvalidRef {
                input: input.to_owned(),
                reason: "reference before `:` cannot be empty".to_owned(),
            });
        }
        if ref_part.starts_with("snap_") {
            let sid = SnapshotId::parse(ref_part).map_err(|e| LoomError::InvalidRef {
                input: input.to_owned(),
                reason: e.to_string(),
            })?;
            (RefTarget::Snapshot(sid), sub)
        } else if ref_part.len() == 64 && ref_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            (RefTarget::DigestPrefix(ref_part.to_ascii_lowercase()), sub)
        } else {
            validate_identifier(ref_part).map_err(|e| LoomError::InvalidRef {
                input: input.to_owned(),
                reason: e.to_string(),
            })?;
            (RefTarget::Unprefixed(ref_part.to_owned()), sub)
        }
    };

    let subpath = match raw_subpath {
        None => Vec::new(),
        Some("") => {
            return Err(LoomError::InvalidRef {
                input: input.to_owned(),
                reason: "subpath after `:` cannot be empty".to_owned(),
            });
        }
        Some("/") => Vec::new(),
        Some(raw) => {
            let trimmed = raw.strip_prefix('/').unwrap_or(raw);
            if trimmed.is_empty() {
                return Err(LoomError::InvalidRef {
                    input: input.to_owned(),
                    reason: "invalid subpath".to_owned(),
                });
            }
            let mut segments = Vec::new();
            for seg in trimmed.split('/') {
                validate_tier_a_name(seg).map_err(|e| LoomError::InvalidRef {
                    input: input.to_owned(),
                    reason: format!("invalid subpath segment `{seg}`: {e}"),
                })?;
                segments.push(seg.to_owned());
            }
            segments
        }
    };

    Ok(ParsedRef { target, subpath })
}

fn split_optional_subpath(s: &str) -> (&str, Option<&str>) {
    match s.split_once(':') {
        Some((head, tail)) => (head, Some(tail)),
        None => (s, None),
    }
}

fn validate_hex_ref(full_input: &str, hex_part: &str) -> Result<String> {
    if hex_part.len() < 8 || hex_part.len() > 64 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(LoomError::InvalidRef {
            input: full_input.to_owned(),
            reason: "digest reference must be 8 to 64 hexadecimal characters".to_owned(),
        });
    }
    Ok(hex_part.to_ascii_lowercase())
}

/// Tier A universal wire entry-name validation (RFC 0001 §6).
pub fn validate_tier_a_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(LoomError::Wire("entry name cannot be empty".to_owned()));
    }
    if name.len() > MAX_PATH_BYTES {
        return Err(LoomError::Wire(format!(
            "entry name exceeds max length ({MAX_PATH_BYTES} bytes)"
        )));
    }
    if name == "." || name == ".." {
        return Err(LoomError::Wire(format!(
            "entry name cannot be `{name}`"
        )));
    }
    if name.bytes().any(|b| matches!(b, 0 | b'/' | b'\\')) {
        return Err(LoomError::Wire(format!(
            "entry name `{name}` contains forbidden NUL, `/`, or `\\`"
        )));
    }
    Ok(())
}

/// Wire-level symlink target validation (RFC 0001 §6):
/// non-empty UTF-8, no NUL, no `\`, relative (must not start with `/` or Windows drive prefix).
pub fn validate_wire_symlink_target(target: &str) -> Result<()> {
    if target.is_empty() {
        return Err(LoomError::Wire("symlink target cannot be empty".to_owned()));
    }
    if target.len() > MAX_PATH_BYTES {
        return Err(LoomError::Wire(format!(
            "symlink target exceeds max length ({MAX_PATH_BYTES} bytes)"
        )));
    }
    if target.bytes().any(|b| matches!(b, 0 | b'\\')) {
        return Err(LoomError::Wire(format!(
            "symlink target `{target}` contains forbidden NUL or `\\`"
        )));
    }
    if target.starts_with('/') {
        return Err(LoomError::Wire(format!(
            "symlink target `{target}` must be relative, not absolute"
        )));
    }
    let bytes = target.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(LoomError::Wire(format!(
            "symlink target `{target}` must not contain a Windows drive prefix"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    pub entries: Vec<TreeEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub name: String,
    pub kind: TreeEntryKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeEntryKind {
    Directory {
        tree_digest: TreeDigest,
    },
    File {
        executable: bool,
        size: u64,
        file_digest: FileDigest,
    },
    Symlink {
        target: String,
    },
}

impl Tree {
    pub fn empty() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Sort entries canonically by raw UTF-8 name bytes and validate invariants.
    pub fn new_canonical(mut entries: Vec<TreeEntry>) -> Result<Self> {
        entries.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
        let tree = Self { entries };
        tree.validate()?;
        Ok(tree)
    }

    pub fn validate(&self) -> Result<()> {
        let mut prev_name: Option<&[u8]> = None;
        for entry in &self.entries {
            validate_tier_a_name(&entry.name)?;
            if let Some(prev) = prev_name
                && prev >= entry.name.as_bytes()
            {
                return Err(LoomError::Wire(format!(
                    "tree entries are not strictly sorted by raw UTF-8 bytes near `{}`",
                    entry.name
                )));
            }
            prev_name = Some(entry.name.as_bytes());
            match &entry.kind {
                TreeEntryKind::Directory { .. } => {}
                TreeEntryKind::File {
                    size, file_digest, ..
                } => {
                    if *size == 0 && *file_digest != FileDigest::EMPTY {
                        return Err(LoomError::Wire(format!(
                            "empty file `{}` must have BLAKE3(\"\") digest",
                            entry.name
                        )));
                    }
                }
                TreeEntryKind::Symlink { target } => {
                    validate_wire_symlink_target(target)?;
                }
            }
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let count = u32::try_from(self.entries.len())
            .map_err(|_| LoomError::Wire("tree entry_count exceeds u32::MAX".to_owned()))?;
        let mut buf = Vec::with_capacity(10 + self.entries.len() * 48);
        buf.extend_from_slice(&WIRE_MAGIC);
        buf.push(WIRE_VERSION_V1);
        buf.push(KIND_TREE);
        buf.extend_from_slice(&count.to_le_bytes());

        for entry in &self.entries {
            write_string(&mut buf, &entry.name)?;
            match &entry.kind {
                TreeEntryKind::Directory { tree_digest } => {
                    buf.push(ENTRY_TAG_DIR);
                    buf.extend_from_slice(tree_digest.as_bytes());
                }
                TreeEntryKind::File {
                    executable,
                    size,
                    file_digest,
                } => {
                    buf.push(ENTRY_TAG_FILE);
                    buf.push(u8::from(*executable));
                    buf.extend_from_slice(&size.to_le_bytes());
                    buf.extend_from_slice(file_digest.as_bytes());
                }
                TreeEntryKind::Symlink { target } => {
                    buf.push(ENTRY_TAG_SYMLINK);
                    write_string(&mut buf, target)?;
                }
            }
        }
        if buf.len() > MAX_OBJECT_BYTES {
            return Err(LoomError::Wire(format!(
                "encoded Tree exceeds MAX_OBJECT_BYTES ({MAX_OBJECT_BYTES})"
            )));
        }
        Ok(buf)
    }

    pub fn digest(&self) -> Result<TreeDigest> {
        let bytes = self.encode()?;
        Ok(TreeDigest(*blake3::hash(&bytes).as_bytes()))
    }

    pub fn encode_with_digest(&self) -> Result<(TreeDigest, Vec<u8>)> {
        let bytes = self.encode()?;
        let digest = TreeDigest(*blake3::hash(&bytes).as_bytes());
        Ok((digest, bytes))
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_OBJECT_BYTES {
            return Err(LoomError::Wire(format!(
                "Tree object exceeds MAX_OBJECT_BYTES ({MAX_OBJECT_BYTES})"
            )));
        }
        let mut cur = Decoder::new(bytes);
        cur.expect_header(KIND_TREE)?;
        let count = cur.read_u32()? as usize;
        // Minimum entry is 4 (name len) + 1 (name) + 1 (tag) + 5 (min payload) = 11 bytes.
        if count > cur.remaining() / 11 + 1 {
            return Err(LoomError::Wire(format!(
                "Tree entry_count {count} exceeds remaining buffer bounds"
            )));
        }
        let mut entries = Vec::with_capacity(count);
        let mut prev_name: Option<Vec<u8>> = None;
        for _ in 0..count {
            let name = cur.read_string()?;
            validate_tier_a_name(&name)?;
            if let Some(prev) = &prev_name
                && prev.as_slice() >= name.as_bytes()
            {
                return Err(LoomError::Wire(format!(
                    "Tree entries not strictly sorted or duplicate name `{name}`"
                )));
            }
            prev_name = Some(name.as_bytes().to_vec());

            let tag = cur.read_u8()?;
            let kind = match tag {
                ENTRY_TAG_DIR => {
                    let digest = TreeDigest(cur.read_digest()?);
                    TreeEntryKind::Directory {
                        tree_digest: digest,
                    }
                }
                ENTRY_TAG_FILE => {
                    let exec_byte = cur.read_u8()?;
                    let executable = match exec_byte {
                        0 => false,
                        1 => true,
                        other => {
                            return Err(LoomError::Wire(format!(
                                "invalid executable flag {other} (must be 0 or 1)"
                            )));
                        }
                    };
                    let size = cur.read_u64()?;
                    let file_digest = FileDigest(cur.read_digest()?);
                    if size == 0 && file_digest != FileDigest::EMPTY {
                        return Err(LoomError::Wire(format!(
                            "empty file `{name}` has non-empty BLAKE3 digest"
                        )));
                    }
                    TreeEntryKind::File {
                        executable,
                        size,
                        file_digest,
                    }
                }
                ENTRY_TAG_SYMLINK => {
                    let target = cur.read_string()?;
                    validate_wire_symlink_target(&target)?;
                    TreeEntryKind::Symlink { target }
                }
                other => {
                    return Err(LoomError::Wire(format!("unknown Tree entry tag {other}")));
                }
            };
            entries.push(TreeEntry { name, kind });
        }
        cur.expect_eof()?;
        Ok(Self { entries })
    }

    pub fn find_entry(&self, name: &str) -> Option<&TreeEntry> {
        self.entries
            .binary_search_by(|e| e.name.as_bytes().cmp(name.as_bytes()))
            .ok()
            .map(|idx| &self.entries[idx])
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkEntry {
    pub length: u32,
    pub chunk_digest: ChunkDigest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkMap {
    pub file_digest: FileDigest,
    pub size: u64,
    pub profile_id: u32,
    pub chunks: Vec<ChunkEntry>,
}

impl ChunkMap {
    pub fn empty(profile_id: u32) -> Self {
        Self {
            file_digest: FileDigest::EMPTY,
            size: 0,
            profile_id,
            chunks: Vec::new(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.profile_id == 0 {
            return Err(LoomError::Wire("profile_id 0 is reserved".to_owned()));
        }
        if self.size == 0 {
            if !self.chunks.is_empty() {
                return Err(LoomError::Wire(
                    "empty file ChunkMap must have 0 chunks".to_owned(),
                ));
            }
            if self.file_digest != FileDigest::EMPTY {
                return Err(LoomError::Wire(
                    "empty file ChunkMap must have BLAKE3(\"\") file_digest".to_owned(),
                ));
            }
            return Ok(());
        }
        if self.chunks.is_empty() {
            return Err(LoomError::Wire(
                "non-empty file ChunkMap must have at least 1 chunk".to_owned(),
            ));
        }
        let mut sum: u64 = 0;
        for chunk in &self.chunks {
            if chunk.length == 0 {
                return Err(LoomError::Wire(
                    "ChunkMap chunk length must be > 0".to_owned(),
                ));
            }
            sum = sum
                .checked_add(u64::from(chunk.length))
                .ok_or_else(|| LoomError::Wire("ChunkMap chunk length sum overflow".to_owned()))?;
        }
        if sum != self.size {
            return Err(LoomError::Wire(format!(
                "ChunkMap chunk length sum ({sum}) does not equal size ({})",
                self.size
            )));
        }
        if self.chunks.len() == 1 && self.chunks[0].chunk_digest.as_file_digest() != self.file_digest
        {
            return Err(LoomError::Wire(
                "single-chunk ChunkMap chunk_digest must equal file_digest".to_owned(),
            ));
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let count = u32::try_from(self.chunks.len())
            .map_err(|_| LoomError::Wire("ChunkMap chunk_count exceeds u32::MAX".to_owned()))?;
        let mut buf = Vec::with_capacity(54 + self.chunks.len() * 36);
        buf.extend_from_slice(&WIRE_MAGIC);
        buf.push(WIRE_VERSION_V1);
        buf.push(KIND_CHUNK_MAP);
        buf.extend_from_slice(self.file_digest.as_bytes());
        buf.extend_from_slice(&self.size.to_le_bytes());
        buf.extend_from_slice(&self.profile_id.to_le_bytes());
        buf.extend_from_slice(&count.to_le_bytes());
        for c in &self.chunks {
            buf.extend_from_slice(&c.length.to_le_bytes());
            buf.extend_from_slice(c.chunk_digest.as_bytes());
        }
        if buf.len() > MAX_OBJECT_BYTES {
            return Err(LoomError::Wire(format!(
                "encoded ChunkMap exceeds MAX_OBJECT_BYTES ({MAX_OBJECT_BYTES})"
            )));
        }
        Ok(buf)
    }

    pub fn digest(&self) -> Result<MapDigest> {
        let bytes = self.encode()?;
        Ok(MapDigest(*blake3::hash(&bytes).as_bytes()))
    }

    pub fn encode_with_digest(&self) -> Result<(MapDigest, Vec<u8>)> {
        let bytes = self.encode()?;
        let digest = MapDigest(*blake3::hash(&bytes).as_bytes());
        Ok((digest, bytes))
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_OBJECT_BYTES {
            return Err(LoomError::Wire(format!(
                "ChunkMap object exceeds MAX_OBJECT_BYTES ({MAX_OBJECT_BYTES})"
            )));
        }
        let mut cur = Decoder::new(bytes);
        cur.expect_header(KIND_CHUNK_MAP)?;
        let file_digest = FileDigest(cur.read_digest()?);
        let size = cur.read_u64()?;
        let profile_id = cur.read_u32()?;
        let count = cur.read_u32()? as usize;
        if count.checked_mul(36) != Some(cur.remaining()) {
            return Err(LoomError::Wire(format!(
                "ChunkMap byte length mismatch for chunk_count {count} (remaining {})",
                cur.remaining()
            )));
        }
        let mut chunks = Vec::with_capacity(count);
        for _ in 0..count {
            let length = cur.read_u32()?;
            let chunk_digest = ChunkDigest(cur.read_digest()?);
            chunks.push(ChunkEntry {
                length,
                chunk_digest,
            });
        }
        cur.expect_eof()?;
        let map = Self {
            file_digest,
            size,
            profile_id,
            chunks,
        };
        map.validate()?;
        Ok(map)
    }
}

fn write_string(buf: &mut Vec<u8>, s: &str) -> Result<()> {
    let len = u32::try_from(s.len())
        .map_err(|_| LoomError::Wire("string length exceeds u32::MAX".to_owned()))?;
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
    Ok(())
}

struct Decoder<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| LoomError::Wire("decoder offset overflow".to_owned()))?;
        if end > self.bytes.len() {
            return Err(LoomError::Wire(format!(
                "unexpected EOF: needed {n} bytes, only {} remaining",
                self.remaining()
            )));
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn expect_header(&mut self, expected_kind: u8) -> Result<()> {
        let magic = self.take(4)?;
        if magic != WIRE_MAGIC {
            return Err(LoomError::Wire("invalid wire magic (expected `LOOM`)".to_owned()));
        }
        let version = self.read_u8()?;
        if version != WIRE_VERSION_V1 {
            return Err(LoomError::Wire(format!(
                "unsupported wire version {version} (expected {WIRE_VERSION_V1})"
            )));
        }
        let kind = self.read_u8()?;
        if kind != expected_kind {
            return Err(LoomError::Wire(format!(
                "unexpected wire object kind {kind} (expected {expected_kind})"
            )));
        }
        Ok(())
    }

    fn read_u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn read_u32(&mut self) -> Result<u32> {
        let b: [u8; 4] = self.take(4)?.try_into().expect("4 bytes");
        Ok(u32::from_le_bytes(b))
    }

    fn read_u64(&mut self) -> Result<u64> {
        let b: [u8; 8] = self.take(8)?.try_into().expect("8 bytes");
        Ok(u64::from_le_bytes(b))
    }

    fn read_digest(&mut self) -> Result<[u8; 32]> {
        Ok(self.take(32)?.try_into().expect("32 bytes"))
    }

    fn read_string(&mut self) -> Result<String> {
        let len = self.read_u32()? as usize;
        let slice = self.take(len)?;
        std::str::from_utf8(slice)
            .map(str::to_owned)
            .map_err(|e| LoomError::Wire(format!("invalid UTF-8 string: {e}")))
    }

    fn expect_eof(&self) -> Result<()> {
        if self.remaining() != 0 {
            return Err(LoomError::Wire(format!(
                "trailing {} byte(s) after object",
                self.remaining()
            )));
        }
        Ok(())
    }
}

/// Resolution result for an in-tree symlink walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedSymlinkTarget {
    Directory,
    File,
    DanglingInsideRoot,
}

/// Validate every symlink in `root_digest` (and its descendants) against
/// root escapes (including chained symlinks) and symlink cycles (RFC 0001 §6).
pub fn validate_tree_symlinks<F>(root_digest: TreeDigest, mut load_tree: F) -> Result<()>
where
    F: FnMut(TreeDigest) -> Result<Tree>,
{
    let mut cache: HashMap<TreeDigest, Tree> = HashMap::new();
    collect_and_check(root_digest, root_digest, &mut Vec::new(), 0, &mut cache, &mut load_tree)
}

fn get_cached_tree<'a, F>(
    digest: TreeDigest,
    cache: &'a mut HashMap<TreeDigest, Tree>,
    load_tree: &mut F,
) -> Result<&'a Tree>
where
    F: FnMut(TreeDigest) -> Result<Tree>,
{
    if let std::collections::hash_map::Entry::Vacant(e) = cache.entry(digest) {
        let tree = load_tree(digest)?;
        e.insert(tree);
    }
    Ok(cache.get(&digest).expect("just inserted"))
}

fn collect_and_check<F>(
    root_digest: TreeDigest,
    current_digest: TreeDigest,
    parent_path: &mut Vec<String>,
    depth: usize,
    cache: &mut HashMap<TreeDigest, Tree>,
    load_tree: &mut F,
) -> Result<()>
where
    F: FnMut(TreeDigest) -> Result<Tree>,
{
    if depth > MAX_TREE_DEPTH {
        return Err(LoomError::Wire(format!(
            "Tree nesting depth exceeds MAX_TREE_DEPTH ({MAX_TREE_DEPTH})"
        )));
    }
    let tree = get_cached_tree(current_digest, cache, load_tree)?.clone();
    for entry in &tree.entries {
        match &entry.kind {
            TreeEntryKind::Directory { tree_digest } => {
                parent_path.push(entry.name.clone());
                collect_and_check(
                    root_digest,
                    *tree_digest,
                    parent_path,
                    depth + 1,
                    cache,
                    load_tree,
                )?;
                parent_path.pop();
            }
            TreeEntryKind::File { .. } => {}
            TreeEntryKind::Symlink { target } => {
                let mut link_path = parent_path.clone();
                link_path.push(entry.name.clone());
                let _ = resolve_symlink_in_tree(
                    root_digest,
                    parent_path,
                    &link_path,
                    target,
                    cache,
                    load_tree,
                )?;
            }
        }
    }
    Ok(())
}

/// Resolve a symlink located at `link_path` (in directory `parent_dir`) within `root_digest`,
/// following intermediate symlink components inside the tree with cycle detection and hop cap.
pub fn resolve_symlink_in_tree<F>(
    root_digest: TreeDigest,
    parent_dir: &[String],
    link_path: &[String],
    initial_target: &str,
    cache: &mut HashMap<TreeDigest, Tree>,
    load_tree: &mut F,
) -> Result<ResolvedSymlinkTarget>
where
    F: FnMut(TreeDigest) -> Result<Tree>,
{
    validate_wire_symlink_target(initial_target).map_err(|e| LoomError::SymlinkInvalid {
        path: link_path.join("/"),
        reason: e.to_string(),
    })?;

    let link_display = link_path.join("/");
    let mut current_dir: Vec<String> = parent_dir.to_vec();
    enum StackItem {
        Segment(String),
        ExitSymlink(Vec<String>),
    }
    let mut remaining: Vec<StackItem> = initial_target
        .split('/')
        .rev()
        .map(|s| StackItem::Segment(s.to_owned()))
        .collect();
    let mut hops: usize = 0;
    let mut active_chain: HashSet<Vec<String>> = HashSet::new();
    active_chain.insert(link_path.to_vec());

    while let Some(item) = remaining.pop() {
        let seg = match item {
            StackItem::ExitSymlink(done_link) => {
                active_chain.remove(&done_link);
                continue;
            }
            StackItem::Segment(s) => s,
        };
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if current_dir.pop().is_none() {
                return Err(LoomError::SymlinkInvalid {
                    path: link_display,
                    reason: format!("target `{initial_target}` escapes above projected root"),
                });
            }
            continue;
        }

        // Look up `current_dir / seg` inside `root_digest`.
        let mut candidate = current_dir.clone();
        candidate.push(seg);
        match lookup_path_in_tree(root_digest, &candidate, cache, load_tree)? {
            None => {
                // Target does not exist in the tree yet; continue lexical check on any remaining
                // components so `missing/../../..` still fails closed on root escape!
                current_dir = candidate;
                while let Some(rest_item) = remaining.pop() {
                    let StackItem::Segment(rest_seg) = rest_item else {
                        continue;
                    };
                    if rest_seg.is_empty() || rest_seg == "." {
                        continue;
                    }
                    if rest_seg == ".." {
                        if current_dir.pop().is_none() {
                            return Err(LoomError::SymlinkInvalid {
                                path: link_display,
                                reason: format!(
                                    "target `{initial_target}` escapes above projected root"
                                ),
                            });
                        }
                    } else {
                        current_dir.push(rest_seg);
                    }
                }
                return Ok(ResolvedSymlinkTarget::DanglingInsideRoot);
            }
            Some(TreeEntryKind::Directory { .. }) => {
                current_dir = candidate;
            }
            Some(TreeEntryKind::File { .. }) => {
                let has_more_segments = remaining
                    .iter()
                    .any(|it| matches!(it, StackItem::Segment(s) if !s.is_empty() && s != "."));
                if !has_more_segments {
                    return Ok(ResolvedSymlinkTarget::File);
                }
                // Traversing through a regular file (e.g. `file/..`) is dangling/ENOTDIR; still
                // check remaining segments lexically for root escape.
                current_dir = candidate;
                while let Some(rest_item) = remaining.pop() {
                    let StackItem::Segment(rest_seg) = rest_item else {
                        continue;
                    };
                    if rest_seg.is_empty() || rest_seg == "." {
                        continue;
                    }
                    if rest_seg == ".." {
                        if current_dir.pop().is_none() {
                            return Err(LoomError::SymlinkInvalid {
                                path: link_display,
                                reason: format!(
                                    "target `{initial_target}` escapes above projected root"
                                ),
                            });
                        }
                    } else {
                        current_dir.push(rest_seg);
                    }
                }
                return Ok(ResolvedSymlinkTarget::DanglingInsideRoot);
            }
            Some(TreeEntryKind::Symlink { target: next_target }) => {
                validate_wire_symlink_target(&next_target).map_err(|e| {
                    LoomError::SymlinkInvalid {
                        path: link_display.clone(),
                        reason: e.to_string(),
                    }
                })?;
                hops += 1;
                if hops > MAX_SYMLINK_HOPS || !active_chain.insert(candidate.clone()) {
                    return Err(LoomError::SymlinkInvalid {
                        path: link_display,
                        reason: format!(
                            "symlink cycle or hop limit ({MAX_SYMLINK_HOPS}) exceeded via `{}`",
                            candidate.join("/")
                        ),
                    });
                }
                // Push sentinel so `candidate` is popped from `active_chain` once its own target
                // segments finish expanding (allowing valid non-cyclic re-entry like `d/../d/f`).
                remaining.push(StackItem::ExitSymlink(candidate));
                for s in next_target.split('/').rev() {
                    remaining.push(StackItem::Segment(s.to_owned()));
                }
            }
        }
    }

    // Reached end of path; classify `current_dir` against the tree.
    if current_dir.is_empty() {
        return Ok(ResolvedSymlinkTarget::Directory);
    }
    match lookup_path_in_tree(root_digest, &current_dir, cache, load_tree)? {
        Some(TreeEntryKind::Directory { .. }) => Ok(ResolvedSymlinkTarget::Directory),
        Some(TreeEntryKind::File { .. }) => Ok(ResolvedSymlinkTarget::File),
        Some(TreeEntryKind::Symlink { .. }) | None => Ok(ResolvedSymlinkTarget::DanglingInsideRoot),
    }
}

fn lookup_path_in_tree<F>(
    root_digest: TreeDigest,
    path: &[String],
    cache: &mut HashMap<TreeDigest, Tree>,
    load_tree: &mut F,
) -> Result<Option<TreeEntryKind>>
where
    F: FnMut(TreeDigest) -> Result<Tree>,
{
    let mut current = root_digest;
    for (i, seg) in path.iter().enumerate() {
        let tree = get_cached_tree(current, cache, load_tree)?;
        let Some(entry) = tree.find_entry(seg) else {
            return Ok(None);
        };
        if i + 1 == path.len() {
            return Ok(Some(entry.kind.clone()));
        }
        match &entry.kind {
            TreeEntryKind::Directory { tree_digest } => {
                current = *tree_digest;
            }
            _ => return Ok(None),
        }
    }
    Ok(Some(TreeEntryKind::Directory {
        tree_digest: root_digest,
    }))
}

/// Tier B portability analysis helpers (RFC 0001 §6).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DirectoryPortability {
    pub case_collisions: Vec<(String, String)>,
    pub unicode_norm_collisions: Vec<(String, String)>,
    pub case_and_norm_collisions: Vec<(String, String)>,
    pub windows_incompatible: Vec<String>,
}

pub fn check_directory_portability(entries: &[TreeEntry]) -> DirectoryPortability {
    let mut report = DirectoryPortability::default();
    let mut by_lower: BTreeMap<String, String> = BTreeMap::new();
    let mut by_nfc: BTreeMap<String, String> = BTreeMap::new();
    let mut by_nfc_lower: BTreeMap<String, String> = BTreeMap::new();

    for entry in entries {
        let name = &entry.name;
        if !is_windows_safe_name(name) {
            report.windows_incompatible.push(name.clone());
        }
        let folded = name.to_lowercase();
        if let Some(prev) = by_lower.get(&folded) {
            report.case_collisions.push((prev.clone(), name.clone()));
        } else {
            by_lower.insert(folded, name.clone());
        }
        let nfc: String = name.nfc().collect();
        if let Some(prev) = by_nfc.get(&nfc) {
            report
                .unicode_norm_collisions
                .push((prev.clone(), name.clone()));
        } else {
            by_nfc.insert(nfc.clone(), name.clone());
        }
        let nfc_lower = nfc.to_lowercase();
        if let Some(prev) = by_nfc_lower.get(&nfc_lower) {
            report
                .case_and_norm_collisions
                .push((prev.clone(), name.clone()));
        } else {
            by_nfc_lower.insert(nfc_lower, name.clone());
        }
    }
    report
}

pub fn is_windows_safe_name(name: &str) -> bool {
    if name.ends_with('.') || name.ends_with(' ') {
        return false;
    }
    if name.bytes().any(|b| {
        b < 0x20 || matches!(b, b'<' | b'>' | b':' | b'"' | b'/' | b'\\' | b'|' | b'?' | b'*')
    }) {
        return false;
    }
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_vectors_match_rfc_0001_bit_for_bit() {
        // 1. Empty payload BLAKE3
        assert_eq!(
            FileDigest::of_bytes(b"").to_canonical(),
            "blake3:af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );

        // 2. Canonical empty Tree
        let empty_tree = Tree::empty();
        let (tree_digest, tree_bytes) = empty_tree.encode_with_digest().unwrap();
        assert_eq!(encode_hex(&tree_bytes), "4c4f4f4d010100000000");
        assert_eq!(
            tree_digest.to_canonical(),
            "blake3:5ed249c62c8516083fa0070bec7109ef4f9ea99ac8cc77d2ca39d602215a5f89"
        );
        assert_eq!(Tree::decode(&tree_bytes).unwrap(), empty_tree);

        // 3. Canonical 54-byte empty ChunkMap (profile_id = 1)
        let empty_map = ChunkMap::empty(PROFILE_FASTCDC_V2020_BASELINE);
        let (map_digest, map_bytes) = empty_map.encode_with_digest().unwrap();
        assert_eq!(map_bytes.len(), 54);
        assert_eq!(
            encode_hex(&map_bytes),
            "4c4f4f4d0102af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f326200000000000000000100000000000000"
        );
        assert_eq!(
            map_digest.to_canonical(),
            "blake3:6da0e27bf0c47f640efa68701ecf3ee49959ec27893e1bebcbef82bb8a2917f7"
        );
        assert_eq!(ChunkMap::decode(&map_bytes).unwrap(), empty_map);
    }

    #[test]
    fn tree_decode_rejects_malformed_inputs() {
        let valid = Tree::new_canonical(vec![
            TreeEntry {
                name: "b.txt".into(),
                kind: TreeEntryKind::File {
                    executable: false,
                    size: 3,
                    file_digest: FileDigest::of_bytes(b"abc"),
                },
            },
            TreeEntry {
                name: "a.txt".into(),
                kind: TreeEntryKind::File {
                    executable: true,
                    size: 0,
                    file_digest: FileDigest::EMPTY,
                },
            },
        ])
        .unwrap();
        let mut bytes = valid.encode().unwrap();
        assert_eq!(Tree::decode(&bytes).unwrap(), valid);

        // Trailing byte rejected
        bytes.push(0x00);
        assert!(Tree::decode(&bytes).is_err());

        // Unsorted entries rejected
        let unsorted = Tree {
            entries: vec![
                TreeEntry {
                    name: "z".into(),
                    kind: TreeEntryKind::Symlink { target: "a".into() },
                },
                TreeEntry {
                    name: "a".into(),
                    kind: TreeEntryKind::Symlink { target: "z".into() },
                },
            ],
        };
        assert!(unsorted.encode().is_err());
    }

    #[test]
    fn chunk_map_decode_rejects_overflow_and_mismatches() {
        let d = ChunkDigest::of_bytes(b"hello");
        let bad = ChunkMap {
            file_digest: FileDigest::of_bytes(b"world"),
            size: 5,
            profile_id: 1,
            chunks: vec![ChunkEntry {
                length: 5,
                chunk_digest: d,
            }],
        };
        assert!(bad.validate().is_err());

        let zero_chunk = ChunkMap {
            file_digest: FileDigest::of_bytes(b"hello"),
            size: 5,
            profile_id: 1,
            chunks: vec![
                ChunkEntry {
                    length: 5,
                    chunk_digest: d,
                },
                ChunkEntry {
                    length: 0,
                    chunk_digest: ChunkDigest(EMPTY_BLAKE3_BYTES),
                },
            ],
        };
        assert!(zero_chunk.validate().is_err());
    }

    #[test]
    fn prefix_aware_ref_parser_handles_colons_and_identifiers() {
        let p1 = parse_ref("blake3:5ed249c62c851608:/bin/clang").unwrap();
        assert_eq!(
            p1.target,
            RefTarget::DigestPrefix("5ed249c62c851608".into())
        );
        assert_eq!(p1.subpath, vec!["bin", "clang"]);

        let p2 = parse_ref("b3:5ED249C6:bin").unwrap();
        assert_eq!(p2.target, RefTarget::DigestPrefix("5ed249c6".into()));
        assert_eq!(p2.subpath, vec!["bin"]);

        let p3 = parse_ref("pin:llvm-19.1.1:/bin").unwrap();
        assert_eq!(p3.target, RefTarget::Pin("llvm-19.1.1".into()));
        assert_eq!(p3.subpath, vec!["bin"]);

        let p4 = parse_ref("lock:toolchain:bin/ld").unwrap();
        assert_eq!(p4.target, RefTarget::Lock("toolchain".into()));
        assert_eq!(p4.subpath, vec!["bin", "ld"]);

        let sid = SnapshotId::generate();
        let p5 = parse_ref(&format!("{sid}:/lib")).unwrap();
        assert_eq!(p5.target, RefTarget::Snapshot(sid));
        assert_eq!(p5.subpath, vec!["lib"]);

        // Reject empty subpath, traversal, double slashes, reserved identifiers
        assert!(parse_ref("llvm-19.1.1:").is_err());
        assert!(parse_ref("pin:foo:").is_err());
        assert!(parse_ref("llvm-19.1.1:../etc").is_err());
        assert!(parse_ref("llvm-19.1.1:bin//clang").is_err());
        assert!(validate_identifier("-bad").is_err());
        assert!(validate_identifier("blake3").is_err());
        assert!(validate_identifier("snap_foo").is_err());
        assert!(validate_identifier(&"a".repeat(64)).is_err());
        assert!(validate_identifier(&"A".repeat(64)).is_err());
    }

    #[test]
    fn raw_wire_decode_and_portability_edge_cases() {
        // Raw Tree with exec_byte = 2 rejected
        let mut bad_exec = vec![b'L', b'O', b'O', b'M', 1, 1];
        bad_exec.extend_from_slice(&1u32.to_le_bytes());
        bad_exec.extend_from_slice(&1u32.to_le_bytes());
        bad_exec.push(b'a');
        bad_exec.push(2); // File
        bad_exec.push(2); // invalid exec byte
        bad_exec.extend_from_slice(&0u64.to_le_bytes());
        bad_exec.extend_from_slice(&EMPTY_BLAKE3_BYTES);
        assert!(Tree::decode(&bad_exec).is_err());

        // Raw Tree with unknown tag 9 rejected
        let mut bad_tag = vec![b'L', b'O', b'O', b'M', 1, 1];
        bad_tag.extend_from_slice(&1u32.to_le_bytes());
        bad_tag.extend_from_slice(&1u32.to_le_bytes());
        bad_tag.push(b'a');
        bad_tag.push(9);
        assert!(Tree::decode(&bad_tag).is_err());

        // Combined case + NFC/NFD collision (`Café` NFC vs `cafe\u{0301}` NFD)
        let entries = vec![
            TreeEntry {
                name: "Caf\u{00e9}".into(),
                kind: TreeEntryKind::File {
                    executable: false,
                    size: 0,
                    file_digest: FileDigest::EMPTY,
                },
            },
            TreeEntry {
                name: "cafe\u{0301}".into(),
                kind: TreeEntryKind::File {
                    executable: false,
                    size: 0,
                    file_digest: FileDigest::EMPTY,
                },
            },
        ];
        let port = check_directory_portability(&entries);
        assert!(port.case_collisions.is_empty());
        assert!(port.unicode_norm_collisions.is_empty());
        assert_eq!(port.case_and_norm_collisions.len(), 1);
    }

    #[test]
    fn symlink_chain_escape_and_cycles_are_rejected() {
        // Construct tree: a/b/up -> ../.. and a/b/escape -> up/../../etc/passwd
        let b_tree = Tree::new_canonical(vec![
            TreeEntry {
                name: "escape".into(),
                kind: TreeEntryKind::Symlink {
                    target: "up/../../etc/passwd".into(),
                },
            },
            TreeEntry {
                name: "up".into(),
                kind: TreeEntryKind::Symlink {
                    target: "../..".into(),
                },
            },
        ])
        .unwrap();
        let b_dig = b_tree.digest().unwrap();
        let a_tree = Tree::new_canonical(vec![TreeEntry {
            name: "b".into(),
            kind: TreeEntryKind::Directory { tree_digest: b_dig },
        }])
        .unwrap();
        let a_dig = a_tree.digest().unwrap();
        let root_tree = Tree::new_canonical(vec![TreeEntry {
            name: "a".into(),
            kind: TreeEntryKind::Directory { tree_digest: a_dig },
        }])
        .unwrap();
        let root_dig = root_tree.digest().unwrap();

        let map: HashMap<TreeDigest, Tree> =
            [(b_dig, b_tree), (a_dig, a_tree), (root_dig, root_tree)]
                .into_iter()
                .collect();

        let err = validate_tree_symlinks(root_dig, |d| Ok(map[&d].clone())).unwrap_err();
        assert!(matches!(err, LoomError::SymlinkInvalid { .. }));

        // Symlink cycle: x -> y, y -> x
        let cyc = Tree::new_canonical(vec![
            TreeEntry {
                name: "x".into(),
                kind: TreeEntryKind::Symlink { target: "y".into() },
            },
            TreeEntry {
                name: "y".into(),
                kind: TreeEntryKind::Symlink { target: "x".into() },
            },
        ])
        .unwrap();
        let cyc_dig = cyc.digest().unwrap();
        let err2 = validate_tree_symlinks(cyc_dig, |_| Ok(cyc.clone())).unwrap_err();
        assert!(matches!(err2, LoomError::SymlinkInvalid { .. }));

        // Valid relative chain inside root: bin/cc -> clang, bin/clang (file)
        let bin = Tree::new_canonical(vec![
            TreeEntry {
                name: "cc".into(),
                kind: TreeEntryKind::Symlink {
                    target: "clang".into(),
                },
            },
            TreeEntry {
                name: "clang".into(),
                kind: TreeEntryKind::File {
                    executable: true,
                    size: 4,
                    file_digest: FileDigest::of_bytes(b"elf!"),
                },
            },
        ])
        .unwrap();
        let bin_dig = bin.digest().unwrap();
        assert!(validate_tree_symlinks(bin_dig, |_| Ok(bin.clone())).is_ok());

        // Valid non-cyclic repeated symlink traversal: `t -> dir_link/../dir_link/file`
        let sub = Tree::new_canonical(vec![TreeEntry {
            name: "file".into(),
            kind: TreeEntryKind::File {
                executable: false,
                size: 0,
                file_digest: FileDigest::EMPTY,
            },
        }])
        .unwrap();
        let sub_dig = sub.digest().unwrap();
        let root_rep = Tree::new_canonical(vec![
            TreeEntry {
                name: "dir".into(),
                kind: TreeEntryKind::Directory {
                    tree_digest: sub_dig,
                },
            },
            TreeEntry {
                name: "dir_link".into(),
                kind: TreeEntryKind::Symlink {
                    target: "dir".into(),
                },
            },
            TreeEntry {
                name: "t".into(),
                kind: TreeEntryKind::Symlink {
                    target: "dir_link/../dir_link/file".into(),
                },
            },
        ])
        .unwrap();
        let root_rep_dig = root_rep.digest().unwrap();
        let rep_map: HashMap<TreeDigest, Tree> =
            [(sub_dig, sub), (root_rep_dig, root_rep)].into_iter().collect();
        assert!(validate_tree_symlinks(root_rep_dig, |d| Ok(rep_map[&d].clone())).is_ok());
    }
}
