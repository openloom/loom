use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::error::{LoomError, Result};
use crate::fs_meta::{sync_dir_barrier, sync_file_barrier};
use crate::wire::{
    Tree, TreeDigest, TreeEntryKind, check_directory_portability, validate_identifier,
    validate_tier_a_name,
};

pub const RECIPE_SCHEMA_V1: u32 = 1;
pub const ADAPTER_VERSION_V1: u32 = 1;
pub const DEFAULT_CACHE_BUDGET_BYTES: u64 = 20 * 1024 * 1024 * 1024; // 20 GiB

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetPlatform {
    Linux,
    Macos,
    Windows,
}

impl TargetPlatform {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Macos => "macos",
            Self::Windows => "windows",
        }
    }

    pub fn all_default() -> Vec<Self> {
        vec![Self::Linux, Self::Macos, Self::Windows]
    }
}

/// Raw TOML schema for `loom.toml` (closed schema via `deny_unknown_fields`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    schema: u32,
    #[serde(default)]
    artifacts: BTreeMap<String, RawArtifact>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawArtifact {
    platforms: Option<Vec<TargetPlatform>>,
    source: RawSource,
    transforms: Vec<RawTransform>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawSource {
    Https(RawHttpsSource),
    Path(RawPathSource),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHttpsSource {
    url: String,
    sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPathSource {
    path: String,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum RawTransform {
    Gunzip,
    Unzstd,
    Raw {
        filename: String,
        #[serde(default)]
        executable: bool,
    },
    Untar,
    Unzip,
    StripPrefix {
        prefix: String,
    },
    Subpath {
        path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecipeSource {
    Https {
        url: String,
        sha256: Option<String>,
    },
    Path {
        /// Normalized project-relative POSIX path (no leading `/`, no `..` escape).
        rel_path: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionOp {
    None,
    Gunzip,
    Unzstd,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnpackOp {
    Raw { filename: String, executable: bool },
    Untar,
    Unzip,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeOp {
    StripPrefix(Vec<String>),
    Subpath(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedPipeline {
    pub compression: CompressionOp,
    pub unpack: UnpackOp,
    pub tree_ops: Vec<TreeOp>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactRecipe {
    pub name: String,
    /// Strictly sorted deduplicated target platforms (defaults to `[Linux, Macos, Windows]`).
    pub platforms: Vec<TargetPlatform>,
    pub source: RecipeSource,
    pub pipeline: NormalizedPipeline,
    /// Canonical `blake3:<64-hex>` digest of the normalized recipe.
    pub recipe_digest: String,
}

#[derive(Debug, Clone)]
pub struct LoomManifest {
    pub manifest_path: PathBuf,
    pub project_dir: PathBuf,
    pub lock_path: PathBuf,
    pub artifacts: BTreeMap<String, ArtifactRecipe>,
}

impl LoomManifest {
    /// Load and strictly validate `loom.toml`. Set `allow_http_for_tests` to `false` in production!
    pub fn load(manifest_path: &Path, allow_http_for_tests: bool) -> Result<Self> {
        let abs_manifest = if manifest_path.is_absolute() {
            manifest_path.to_path_buf()
        } else {
            std::env::current_dir()?.join(manifest_path)
        };
        let raw_str = fs::read_to_string(&abs_manifest).map_err(|e| LoomError::RecipeInvalid {
            path: abs_manifest.clone(),
            reason: format!("cannot read manifest: {e}"),
            help: None,
        })?;
        let parsed: RawManifest =
            toml::from_str(&raw_str).map_err(|e| LoomError::RecipeInvalid {
                path: abs_manifest.clone(),
                reason: format!("invalid TOML or unknown field: {e}"),
                help: Some("Check `loom.toml` against RFC 0004 schema = 1.".to_owned()),
            })?;

        if parsed.schema != RECIPE_SCHEMA_V1 {
            return Err(LoomError::RecipeInvalid {
                path: abs_manifest,
                reason: format!(
                    "unsupported manifest schema version {} (expected {RECIPE_SCHEMA_V1})",
                    parsed.schema
                ),
                help: Some("Upgrade Loom or set `schema = 1`.".to_owned()),
            });
        }
        if parsed.artifacts.is_empty() {
            return Err(LoomError::RecipeInvalid {
                path: abs_manifest,
                reason: "manifest defines zero `[artifacts.<name>]` entries".to_owned(),
                help: None,
            });
        }

        let project_dir = abs_manifest
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let canonical_project =
            fs::canonicalize(&project_dir).unwrap_or_else(|_| project_dir.clone());
        let lock_path = canonical_project.join("loom.lock");

        let mut artifacts = BTreeMap::new();
        for (name, raw) in parsed.artifacts {
            validate_identifier(&name).map_err(|e| LoomError::RecipeInvalid {
                path: abs_manifest.clone(),
                reason: format!("invalid artifact name `{name}`: {e}"),
                help: None,
            })?;

            // Validate & canonicalize `platforms`.
            let platforms = match raw.platforms {
                None => TargetPlatform::all_default(),
                Some(list) => {
                    if list.is_empty() {
                        return Err(LoomError::RecipeInvalid {
                            path: abs_manifest.clone(),
                            reason: format!("artifact `{name}` has empty `platforms` array"),
                            help: None,
                        });
                    }
                    let mut seen = HashSet::new();
                    for &p in &list {
                        if !seen.insert(p) {
                            return Err(LoomError::RecipeInvalid {
                                path: abs_manifest.clone(),
                                reason: format!(
                                    "artifact `{name}` lists duplicate platform `{}`",
                                    p.as_str()
                                ),
                                help: None,
                            });
                        }
                    }
                    let mut sorted = list;
                    sorted.sort();
                    sorted
                }
            };

            // Validate `source`.
            let source = match raw.source {
                RawSource::Https(hs) => {
                    let ok_scheme = hs.url.starts_with("https://")
                        || (allow_http_for_tests && hs.url.starts_with("http://"));
                    if !ok_scheme {
                        return Err(LoomError::RecipeInvalid {
                            path: abs_manifest.clone(),
                            reason: format!(
                                "artifact `{name}` URL `{}` must use `https://`",
                                hs.url
                            ),
                            help: Some(
                                "Plain `http://` URLs are rejected to prevent downgrade/tampering."
                                    .to_owned(),
                            ),
                        });
                    }
                    let sha256 = match hs.sha256 {
                        None => None,
                        Some(s) => Some(normalize_sha256(&abs_manifest, &name, &s)?),
                    };
                    RecipeSource::Https {
                        url: hs.url,
                        sha256,
                    }
                }
                RawSource::Path(ps) => {
                    let rel = normalize_project_rel_path(&abs_manifest, &name, &ps.path)?;
                    RecipeSource::Path { rel_path: rel }
                }
            };

            // Validate strict transform phase order: `decompress* -> unpack (exact 1) -> tree*`.
            let pipeline = validate_transforms(&abs_manifest, &name, raw.transforms)?;
            let recipe_digest = compute_recipe_digest(&platforms, &source, &pipeline);

            artifacts.insert(
                name.clone(),
                ArtifactRecipe {
                    name,
                    platforms,
                    source,
                    pipeline,
                    recipe_digest,
                },
            );
        }

        Ok(Self {
            manifest_path: canonical_project.join(
                abs_manifest
                    .file_name()
                    .unwrap_or_else(|| std::ffi::OsStr::new("loom.toml")),
            ),
            project_dir: canonical_project,
            lock_path,
            artifacts,
        })
    }

    pub fn resolve_manifest_path(override_path: Option<&Path>) -> Result<PathBuf> {
        if let Some(p) = override_path {
            return Ok(p.to_path_buf());
        }
        let cwd = std::env::current_dir()?;
        if let Some(found) = discover_manifest_upward(&cwd) {
            return Ok(found);
        }
        Err(LoomError::RecipeInvalid {
            path: cwd.join("loom.toml"),
            reason: "no `loom.toml` found in current directory or enclosing repository".to_owned(),
            help: Some("Create a `loom.toml` or pass `--manifest <path>`.".to_owned()),
        })
    }
}

/// Resolved workspace directory and optional `loom.toml` / `loom.lock` paths (RFC 0005 §4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceLocation {
    pub root_dir: PathBuf,
    pub manifest_path: Option<PathBuf>,
    pub lockfile_path: Option<PathBuf>,
}

/// Walk upward from `start_dir` to find the nearest enclosing `loom.toml`,
/// stopping after inspecting a directory that contains `.git` (file or directory).
pub fn discover_manifest_upward(start_dir: &Path) -> Option<PathBuf> {
    let mut cur = Some(start_dir);
    while let Some(dir) = cur {
        let candidate = dir.join("loom.toml");
        if candidate.is_file() {
            return Some(candidate);
        }
        if dir.join(".git").exists() {
            break;
        }
        cur = dir.parent();
    }
    None
}

/// Resolve the active workspace for inspection commands (RFC 0005 §4):
/// - If `manifest_override` is given, resolve relative paths against `start_dir`, validate
///   it is a regular file, and root the workspace at its directory.
/// - Otherwise walk upward from `start_dir` looking for `loom.toml` or `loom.lock`,
///   stopping after inspecting any directory containing `.git` (file or folder).
pub fn discover_workspace(
    manifest_override: Option<&Path>,
    start_dir: &Path,
) -> Result<Option<WorkspaceLocation>> {
    let abs_start = if start_dir.is_absolute() {
        start_dir.to_path_buf()
    } else {
        std::env::current_dir()?.join(start_dir)
    };
    let canon_start = fs::canonicalize(&abs_start).unwrap_or(abs_start);

    if let Some(override_path) = manifest_override {
        let abs = if override_path.is_absolute() {
            override_path.to_path_buf()
        } else {
            canon_start.join(override_path)
        };
        if !abs.is_file() {
            return Err(LoomError::RecipeInvalid {
                path: abs,
                reason: "manifest file does not exist or is not a file".to_owned(),
                help: Some("Pass an existing `loom.toml` file path to `--manifest`.".to_owned()),
            });
        }
        let parent = abs
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let root_dir = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        let manifest_path = root_dir.join(
            abs.file_name()
                .unwrap_or_else(|| std::ffi::OsStr::new("loom.toml")),
        );
        let lock_candidate = root_dir.join("loom.lock");
        let lockfile_path = lock_candidate.is_file().then_some(lock_candidate);
        return Ok(Some(WorkspaceLocation {
            root_dir,
            manifest_path: Some(manifest_path),
            lockfile_path,
        }));
    }

    let mut cur = Some(canon_start.as_path());
    while let Some(dir) = cur {
        let m = dir.join("loom.toml");
        let l = dir.join("loom.lock");
        let has_m = m.is_file();
        let has_l = l.is_file();
        if has_m || has_l {
            let root_dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
            return Ok(Some(WorkspaceLocation {
                manifest_path: has_m.then(|| root_dir.join("loom.toml")),
                lockfile_path: has_l.then(|| root_dir.join("loom.lock")),
                root_dir,
            }));
        }
        if dir.join(".git").exists() {
            break;
        }
        cur = dir.parent();
    }
    Ok(None)
}

fn normalize_sha256(manifest_path: &Path, artifact: &str, raw: &str) -> Result<String> {
    let hex = raw.strip_prefix("sha256:").unwrap_or(raw);
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(LoomError::RecipeInvalid {
            path: manifest_path.to_path_buf(),
            reason: format!(
                "artifact `{artifact}` has invalid `sha256` checksum `{raw}` (expected 64 hex chars)"
            ),
            help: None,
        });
    }
    Ok(format!("sha256:{}", hex.to_ascii_lowercase()))
}

fn normalize_project_rel_path(manifest_path: &Path, artifact: &str, raw: &str) -> Result<String> {
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') || raw.starts_with('/') {
        return Err(LoomError::RecipeInvalid {
            path: manifest_path.to_path_buf(),
            reason: format!(
                "artifact `{artifact}` local path `{raw}` must be a project-relative POSIX path"
            ),
            help: None,
        });
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(LoomError::RecipeInvalid {
            path: manifest_path.to_path_buf(),
            reason: format!("artifact `{artifact}` local path `{raw}` cannot use a drive prefix"),
            help: None,
        });
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(LoomError::RecipeInvalid {
                path: manifest_path.to_path_buf(),
                reason: format!(
                    "artifact `{artifact}` local path `{raw}` must not contain `..` traversal"
                ),
                help: None,
            });
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return Err(LoomError::RecipeInvalid {
            path: manifest_path.to_path_buf(),
            reason: format!("artifact `{artifact}` local path `{raw}` resolves to empty path"),
            help: None,
        });
    }
    Ok(parts.join("/"))
}

fn parse_rel_tree_segments(manifest_path: &Path, artifact: &str, raw: &str) -> Result<Vec<String>> {
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.contains('\\')
        || raw.contains('\0')
    {
        return Err(LoomError::RecipeInvalid {
            path: manifest_path.to_path_buf(),
            reason: format!(
                "artifact `{artifact}` transform path `{raw}` must be a normalized relative path without leading/trailing `/`"
            ),
            help: None,
        });
    }
    let mut segs = Vec::new();
    for seg in raw.split('/') {
        validate_tier_a_name(seg).map_err(|e| LoomError::RecipeInvalid {
            path: manifest_path.to_path_buf(),
            reason: format!("artifact `{artifact}` transform segment `{seg}`: {e}"),
            help: None,
        })?;
        segs.push(seg.to_owned());
    }
    Ok(segs)
}

fn validate_transforms(
    manifest_path: &Path,
    artifact: &str,
    raw_ops: Vec<RawTransform>,
) -> Result<NormalizedPipeline> {
    if raw_ops.is_empty() {
        return Err(LoomError::RecipeInvalid {
            path: manifest_path.to_path_buf(),
            reason: format!("artifact `{artifact}` must specify at least one unpack transform"),
            help: None,
        });
    }

    let mut phase: u8 = 0; // 0 = decompress, 1 = unpack, 2 = tree
    let mut compression = CompressionOp::None;
    let mut unpack: Option<UnpackOp> = None;
    let mut tree_ops = Vec::new();

    for step in raw_ops {
        match step {
            RawTransform::Gunzip | RawTransform::Unzstd => {
                if phase > 0 {
                    return Err(LoomError::RecipeInvalid {
                        path: manifest_path.to_path_buf(),
                        reason: format!(
                            "artifact `{artifact}`: decompression must appear before unpack/tree steps"
                        ),
                        help: None,
                    });
                }
                if compression != CompressionOp::None {
                    return Err(LoomError::RecipeInvalid {
                        path: manifest_path.to_path_buf(),
                        reason: format!(
                            "artifact `{artifact}`: chained decompressors are forbidden in v1"
                        ),
                        help: None,
                    });
                }
                compression = match step {
                    RawTransform::Gunzip => CompressionOp::Gunzip,
                    RawTransform::Unzstd => CompressionOp::Unzstd,
                    _ => unreachable!(),
                };
            }
            RawTransform::Raw {
                filename,
                executable,
            } => {
                if phase >= 1 {
                    return Err(LoomError::RecipeInvalid {
                        path: manifest_path.to_path_buf(),
                        reason: format!(
                            "artifact `{artifact}`: exactly one unpack step is allowed"
                        ),
                        help: None,
                    });
                }
                validate_tier_a_name(&filename).map_err(|e| LoomError::RecipeInvalid {
                    path: manifest_path.to_path_buf(),
                    reason: format!("artifact `{artifact}` raw filename `{filename}`: {e}"),
                    help: None,
                })?;
                unpack = Some(UnpackOp::Raw {
                    filename,
                    executable,
                });
                phase = 1;
            }
            RawTransform::Untar => {
                if phase >= 1 {
                    return Err(LoomError::RecipeInvalid {
                        path: manifest_path.to_path_buf(),
                        reason: format!(
                            "artifact `{artifact}`: exactly one unpack step is allowed"
                        ),
                        help: None,
                    });
                }
                unpack = Some(UnpackOp::Untar);
                phase = 1;
            }
            RawTransform::Unzip => {
                if phase >= 1 {
                    return Err(LoomError::RecipeInvalid {
                        path: manifest_path.to_path_buf(),
                        reason: format!(
                            "artifact `{artifact}`: exactly one unpack step is allowed"
                        ),
                        help: None,
                    });
                }
                if compression != CompressionOp::None {
                    return Err(LoomError::RecipeInvalid {
                        path: manifest_path.to_path_buf(),
                        reason: format!(
                            "artifact `{artifact}`: `unzip` may not follow a streaming decompressor"
                        ),
                        help: None,
                    });
                }
                unpack = Some(UnpackOp::Unzip);
                phase = 1;
            }
            RawTransform::StripPrefix { prefix } => {
                if phase == 0 {
                    return Err(LoomError::RecipeInvalid {
                        path: manifest_path.to_path_buf(),
                        reason: format!(
                            "artifact `{artifact}`: `strip_prefix` must follow `untar` or `unzip`"
                        ),
                        help: None,
                    });
                }
                if matches!(unpack, Some(UnpackOp::Raw { .. })) {
                    return Err(LoomError::RecipeInvalid {
                        path: manifest_path.to_path_buf(),
                        reason: format!(
                            "artifact `{artifact}`: `strip_prefix` is not valid after `raw`"
                        ),
                        help: None,
                    });
                }
                if tree_ops.iter().any(|op| matches!(op, TreeOp::Subpath(_))) {
                    return Err(LoomError::RecipeInvalid {
                        path: manifest_path.to_path_buf(),
                        reason: format!(
                            "artifact `{artifact}`: `strip_prefix` must appear before `subpath`"
                        ),
                        help: Some("Place `strip_prefix` before `subpath` in `transforms`.".to_owned()),
                    });
                }
                let segs = parse_rel_tree_segments(manifest_path, artifact, &prefix)?;
                tree_ops.push(TreeOp::StripPrefix(segs));
                phase = 2;
            }
            RawTransform::Subpath { path } => {
                if phase == 0 {
                    return Err(LoomError::RecipeInvalid {
                        path: manifest_path.to_path_buf(),
                        reason: format!(
                            "artifact `{artifact}`: `subpath` must follow `untar` or `unzip`"
                        ),
                        help: None,
                    });
                }
                if matches!(unpack, Some(UnpackOp::Raw { .. })) {
                    return Err(LoomError::RecipeInvalid {
                        path: manifest_path.to_path_buf(),
                        reason: format!("artifact `{artifact}`: `subpath` is not valid after `raw`"),
                        help: None,
                    });
                }
                let segs = parse_rel_tree_segments(manifest_path, artifact, &path)?;
                tree_ops.push(TreeOp::Subpath(segs));
                phase = 2;
            }
        }
    }

    let Some(unpack) = unpack else {
        return Err(LoomError::RecipeInvalid {
            path: manifest_path.to_path_buf(),
            reason: format!(
                "artifact `{artifact}`: missing required unpack step (`raw`, `untar`, or `unzip`)"
            ),
            help: None,
        });
    };

    Ok(NormalizedPipeline {
        compression,
        unpack,
        tree_ops,
    })
}

fn compute_recipe_digest(
    platforms: &[TargetPlatform],
    source: &RecipeSource,
    pipeline: &NormalizedPipeline,
) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"LOOM_RECIPE_V1\0");
    h.update(&(platforms.len() as u32).to_le_bytes());
    for p in platforms {
        h.update(p.as_str().as_bytes());
        h.update(b"\0");
    }
    match source {
        RecipeSource::Https { url, sha256 } => {
            h.update(b"https\0");
            h.update(url.as_bytes());
            h.update(b"\0");
            if let Some(s) = sha256 {
                h.update(b"1");
                h.update(s.as_bytes());
            } else {
                h.update(b"0");
            }
        }
        RecipeSource::Path { rel_path } => {
            h.update(b"path\0");
            h.update(rel_path.as_bytes());
            h.update(b"\0");
        }
    }
    match pipeline.compression {
        CompressionOp::None => h.update(b"comp:none\0"),
        CompressionOp::Gunzip => h.update(b"comp:gunzip\0"),
        CompressionOp::Unzstd => h.update(b"comp:unzstd\0"),
    };
    match &pipeline.unpack {
        UnpackOp::Raw {
            filename,
            executable,
        } => {
            h.update(b"unpack:raw\0");
            h.update(filename.as_bytes());
            h.update(&[u8::from(*executable)]);
        }
        UnpackOp::Untar => {
            h.update(b"unpack:untar\0");
        }
        UnpackOp::Unzip => {
            h.update(b"unpack:unzip\0");
        }
    }
    h.update(&(pipeline.tree_ops.len() as u32).to_le_bytes());
    for op in &pipeline.tree_ops {
        match op {
            TreeOp::StripPrefix(segs) => {
                h.update(b"strip_prefix\0");
                h.update(segs.join("/").as_bytes());
                h.update(b"\0");
            }
            TreeOp::Subpath(segs) => {
                h.update(b"subpath\0");
                h.update(segs.join("/").as_bytes());
                h.update(b"\0");
            }
        }
    }
    format!("blake3:{}", h.finalize().to_hex())
}

// ============================================================================
// `loom.lock` schema
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoomLock {
    pub schema: u32,
    #[serde(default, rename = "artifact")]
    pub artifacts: Vec<LockedArtifact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedArtifact {
    pub name: String,
    pub recipe_digest: String,
    pub platforms: Vec<TargetPlatform>,
    pub source: LockedSource,
    pub pipeline: LockedPipeline,
    pub output: LockedOutput,
    pub portability: PortabilityFacts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum LockedSource {
    Https {
        url: String,
        size: u64,
        blake3: String,
        sha256: String,
    },
    Path {
        path: String,
        size: u64,
        blake3: String,
        sha256: String,
    },
}

impl LockedSource {
    pub fn size(&self) -> u64 {
        match self {
            Self::Https { size, .. } | Self::Path { size, .. } => *size,
        }
    }

    pub fn blake3(&self) -> &str {
        match self {
            Self::Https { blake3, .. } | Self::Path { blake3, .. } => blake3,
        }
    }

    pub fn sha256(&self) -> &str {
        match self {
            Self::Https { sha256, .. } | Self::Path { sha256, .. } => sha256,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedPipeline {
    pub adapter_version: u32,
    pub steps: Vec<LockedStep>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedStep {
    pub op: String,
    pub version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedOutput {
    pub wire_version: u32,
    pub tree_digest: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortabilityFacts {
    pub windows_invalid_names: bool,
    pub case_collisions: bool,
    pub unicode_normalization_collisions: bool,
    pub has_symlinks: bool,
}

impl NormalizedPipeline {
    pub fn to_locked_pipeline(&self) -> LockedPipeline {
        let mut steps = Vec::new();
        match self.compression {
            CompressionOp::None => {}
            CompressionOp::Gunzip => steps.push(LockedStep {
                op: "gunzip".into(),
                version: 1,
                filename: None,
                executable: None,
                prefix: None,
                path: None,
            }),
            CompressionOp::Unzstd => steps.push(LockedStep {
                op: "unzstd".into(),
                version: 1,
                filename: None,
                executable: None,
                prefix: None,
                path: None,
            }),
        }
        match &self.unpack {
            UnpackOp::Raw {
                filename,
                executable,
            } => steps.push(LockedStep {
                op: "raw".into(),
                version: 1,
                filename: Some(filename.clone()),
                executable: Some(*executable),
                prefix: None,
                path: None,
            }),
            UnpackOp::Untar => steps.push(LockedStep {
                op: "untar".into(),
                version: 1,
                filename: None,
                executable: None,
                prefix: None,
                path: None,
            }),
            UnpackOp::Unzip => steps.push(LockedStep {
                op: "unzip".into(),
                version: 1,
                filename: None,
                executable: None,
                prefix: None,
                path: None,
            }),
        }
        for op in &self.tree_ops {
            match op {
                TreeOp::StripPrefix(segs) => steps.push(LockedStep {
                    op: "strip_prefix".into(),
                    version: 1,
                    filename: None,
                    executable: None,
                    prefix: Some(segs.join("/")),
                    path: None,
                }),
                TreeOp::Subpath(segs) => steps.push(LockedStep {
                    op: "subpath".into(),
                    version: 1,
                    filename: None,
                    executable: None,
                    prefix: None,
                    path: Some(segs.join("/")),
                }),
            }
        }
        LockedPipeline {
            adapter_version: ADAPTER_VERSION_V1,
            steps,
        }
    }
}

impl LoomLock {
    pub fn load(lock_path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(lock_path).map_err(|e| LoomError::LockfileDrift {
            path: lock_path.to_path_buf(),
            reason: format!("cannot read lockfile: {e}"),
        })?;
        let lock: Self = toml::from_str(&raw).map_err(|e| LoomError::LockfileDrift {
            path: lock_path.to_path_buf(),
            reason: format!("invalid `loom.lock` TOML: {e}"),
        })?;
        if lock.schema != RECIPE_SCHEMA_V1 {
            return Err(LoomError::LockfileDrift {
                path: lock_path.to_path_buf(),
                reason: format!(
                    "unsupported `loom.lock` schema {} (expected {RECIPE_SCHEMA_V1})",
                    lock.schema
                ),
            });
        }
        let mut seen_names = HashSet::new();
        for art in &lock.artifacts {
            if !seen_names.insert(art.name.as_str()) {
                return Err(LoomError::LockfileDrift {
                    path: lock_path.to_path_buf(),
                    reason: format!("duplicate `[[artifact]]` entry `{}` in `loom.lock`", art.name),
                });
            }
            if art.pipeline.adapter_version != ADAPTER_VERSION_V1 {
                return Err(LoomError::LockfileDrift {
                    path: lock_path.to_path_buf(),
                    reason: format!(
                        "unsupported adapter_version {} for `{}` (expected {ADAPTER_VERSION_V1})",
                        art.pipeline.adapter_version, art.name
                    ),
                });
            }
            for step in &art.pipeline.steps {
                if step.version != 1 {
                    return Err(LoomError::LockfileDrift {
                        path: lock_path.to_path_buf(),
                        reason: format!(
                            "unsupported transform `{}` version {} for `{}` (expected 1)",
                            step.op, step.version, art.name
                        ),
                    });
                }
            }
            if art.output.wire_version != 1 {
                return Err(LoomError::LockfileDrift {
                    path: lock_path.to_path_buf(),
                    reason: format!(
                        "unsupported wire_version {} for `{}` (expected 1)",
                        art.output.wire_version, art.name
                    ),
                });
            }
        }
        Ok(lock)
    }

    pub fn write_atomic(&self, lock_path: &Path) -> Result<()> {
        let mut sorted = self.clone();
        sorted.artifacts.sort_by(|a, b| a.name.cmp(&b.name));
        let body = toml::to_string_pretty(&sorted)
            .map_err(|e| LoomError::Wire(format!("failed to serialize loom.lock: {e}")))?;
        let full = format!(
            "# This file is automatically @generated by Loom.\n# Do not edit manually; run `loom lock` to update.\n{body}"
        );
        let parent = lock_path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let mut tmp = NamedTempFile::new_in(parent)?;
        tmp.write_all(full.as_bytes())?;
        sync_file_barrier(tmp.as_file())?;
        tmp.persist(lock_path).map_err(|e| LoomError::Io(e.error))?;
        sync_dir_barrier(parent)?;
        Ok(())
    }

    pub fn find(&self, name: &str) -> Option<&LockedArtifact> {
        self.artifacts.iter().find(|a| a.name == name)
    }
}

/// Compute RFC 0004 §2 portability facts over a canonical `Tree` DAG and collect exact offending
/// paths for diagnostics.
#[derive(Debug, Default)]
pub struct PortabilityDiagnostic {
    pub facts: PortabilityFacts,
    pub windows_invalid_paths: Vec<String>,
    pub case_collision_paths: Vec<String>,
    pub unicode_collision_paths: Vec<String>,
}

pub fn compute_tree_portability(
    root_digest: TreeDigest,
    trees: &HashMap<TreeDigest, Tree>,
) -> Result<PortabilityDiagnostic> {
    let mut diag = PortabilityDiagnostic::default();

    fn walk(
        digest: TreeDigest,
        rel_dir: &mut Vec<String>,
        trees: &HashMap<TreeDigest, Tree>,
        diag: &mut PortabilityDiagnostic,
    ) -> Result<()> {
        let tree = trees
            .get(&digest)
            .ok_or_else(|| LoomError::NotFound(digest.to_canonical()))?;
        let dp = check_directory_portability(&tree.entries);
        let prefix = if rel_dir.is_empty() {
            String::new()
        } else {
            format!("{}/", rel_dir.join("/"))
        };

        for bad in dp.windows_incompatible {
            diag.facts.windows_invalid_names = true;
            diag.windows_invalid_paths.push(format!("{prefix}{bad}"));
        }
        let mut seen_case_pairs: HashSet<(String, String)> = HashSet::new();
        for (a, b) in dp.case_collisions {
            diag.facts.case_collisions = true;
            seen_case_pairs.insert((a.clone(), b.clone()));
            diag.case_collision_paths
                .push(format!("{prefix}{a} vs {prefix}{b}"));
        }
        let mut seen_norm_pairs: HashSet<(String, String)> = HashSet::new();
        for (a, b) in dp.unicode_norm_collisions {
            diag.facts.unicode_normalization_collisions = true;
            seen_norm_pairs.insert((a.clone(), b.clone()));
            diag.unicode_collision_paths
                .push(format!("{prefix}{a} vs {prefix}{b}"));
        }
        // Combined case + Unicode NFC/NFD collisions (e.g. `CAF\u{00C9}` vs `cafe\u{0301}`):
        // collide on macOS (case + normalization insensitive) even when neither pure check fired.
        for (a, b) in dp.case_and_norm_collisions {
            if !seen_case_pairs.contains(&(a.clone(), b.clone()))
                && !seen_norm_pairs.contains(&(a.clone(), b.clone()))
            {
                diag.facts.unicode_normalization_collisions = true;
                diag.unicode_collision_paths
                    .push(format!("{prefix}{a} vs {prefix}{b}"));
            }
        }

        for entry in &tree.entries {
            match &entry.kind {
                TreeEntryKind::Directory { tree_digest } => {
                    rel_dir.push(entry.name.clone());
                    walk(*tree_digest, rel_dir, trees, diag)?;
                    rel_dir.pop();
                }
                TreeEntryKind::Symlink { .. } => {
                    diag.facts.has_symlinks = true;
                }
                TreeEntryKind::File { .. } => {}
            }
        }
        Ok(())
    }

    walk(root_digest, &mut Vec::new(), trees, &mut diag)?;
    Ok(diag)
}

/// Fail fast during `loom lock` if computed portability facts violate any platform in `platforms`.
pub fn enforce_declared_platforms(
    artifact: &str,
    platforms: &[TargetPlatform],
    diag: &PortabilityDiagnostic,
) -> Result<()> {
    let mut violations = Vec::new();
    if platforms.contains(&TargetPlatform::Windows) {
        if diag.facts.windows_invalid_names {
            violations.push(format!(
                "windows: invalid filename(s) [{}]",
                diag.windows_invalid_paths
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if diag.facts.case_collisions {
            violations.push(format!(
                "windows: case collision(s) [{}]",
                diag.case_collision_paths
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    if platforms.contains(&TargetPlatform::Macos) {
        if diag.facts.case_collisions {
            violations.push(format!(
                "macos: case collision(s) [{}]",
                diag.case_collision_paths
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if diag.facts.unicode_normalization_collisions {
            violations.push(format!(
                "macos: Unicode NFC/NFD collision(s) [{}]",
                diag.unicode_collision_paths
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    if !violations.is_empty() {
        return Err(LoomError::PlatformIncompatible {
            artifact: artifact.to_owned(),
            reason: violations.join("; "),
        });
    }
    Ok(())
}

// ============================================================================
// `~/.loom/config.toml` & human byte-size parsing
// ============================================================================

#[derive(Debug, Clone)]
pub struct LoomConfig {
    pub cache_budget_bytes: u64,
    pub auto_gc: bool,
}

impl Default for LoomConfig {
    fn default() -> Self {
        Self {
            cache_budget_bytes: DEFAULT_CACHE_BUDGET_BYTES,
            auto_gc: true,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    cache: Option<RawCacheConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCacheConfig {
    budget: Option<String>,
    auto_gc: Option<bool>,
}

impl LoomConfig {
    pub fn load_for_store(store_root: &Path) -> Result<Self> {
        // Check `<store_root>/config.toml` first; fall back to `~/.loom/config.toml` ONLY when
        // using the default `~/.loom/store/v1` store so isolated `--store` paths don't inherit
        // host user settings unexpectedly!
        let store_cfg = store_root.join("config.toml");
        let cfg_path = if store_cfg.exists() {
            Some(store_cfg)
        } else {
            dirs::home_dir()
                .filter(|h| store_root == h.join(".loom").join("store").join("v1"))
                .map(|h| h.join(".loom").join("config.toml"))
                .filter(|p| p.exists())
        };
        let Some(path) = cfg_path else {
            return Ok(Self::default());
        };
        let text = fs::read_to_string(&path)?;
        let parsed: RawConfig = toml::from_str(&text).map_err(|e| LoomError::RecipeInvalid {
            path,
            reason: format!("invalid config.toml: {e}"),
            help: None,
        })?;
        let mut cfg = Self::default();
        if let Some(c) = parsed.cache {
            if let Some(b) = c.budget {
                cfg.cache_budget_bytes = parse_byte_size(&b)?;
            }
            if let Some(ag) = c.auto_gc {
                cfg.auto_gc = ag;
            }
        }
        Ok(cfg)
    }
}

/// Parse human byte sizes (`"20GiB"`, `"500MiB"`, `"10MB"`, `"4096"`, `"0"`).
pub fn parse_byte_size(s: &str) -> Result<u64> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(LoomError::Wire("empty byte size".to_owned()));
    }
    let idx = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let num: u64 = trimmed[..idx]
        .parse()
        .map_err(|_| LoomError::Wire(format!("invalid byte size `{s}`")))?;
    let unit = trimmed[idx..].trim().to_ascii_lowercase();
    let mult: u64 = match unit.as_str() {
        "" | "b" => 1,
        "k" | "kb" => 1_000,
        "kib" => 1024,
        "m" | "mb" => 1_000_000,
        "mib" => 1024 * 1024,
        "g" | "gb" => 1_000_000_000,
        "gib" => 1024 * 1024 * 1024,
        "t" | "tb" => 1_000_000_000_000,
        "tib" => 1024 * 1024 * 1024 * 1024,
        _ => {
            return Err(LoomError::Wire(format!(
                "unknown byte size unit `{}` in `{s}`",
                &trimmed[idx..]
            )));
        }
    };
    num.checked_mul(mult)
        .ok_or_else(|| LoomError::Wire(format!("byte size `{s}` overflows u64")))
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}
