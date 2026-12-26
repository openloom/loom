use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};

use crate::diag::{InspectionOutcome, LoomWarning, WarningCollector};
use crate::error::{LoomError, Result};
use crate::inspect::{Observation, ObservationSource};
use crate::recipe::{
    ADAPTER_VERSION_V1, LoomLock, LoomManifest, RECIPE_SCHEMA_V1, RecipeSource, discover_workspace,
};
use crate::wire::{TreeDigest, validate_identifier, validate_tier_a_name};

// ============================================================================
// `loom config check` (RFC 0007 §5)
// ============================================================================

#[derive(Debug, Clone, Default)]
pub struct ConfigCheckOptions {
    pub manifest_path: Option<PathBuf>,
    pub start_dir: Option<PathBuf>,
    pub frozen: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConfigDiagnostic {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    pub field: String,
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigArtifactLockState {
    Synced,
    LockfileDrifted,
    Unlocked,
    StaleInLockfile,
    NoLockfile,
    InvalidManifest,
}

impl ConfigArtifactLockState {
    pub fn human_label(self) -> &'static str {
        match self {
            Self::Synced => "ok",
            Self::LockfileDrifted => "drifted",
            Self::Unlocked => "unlocked",
            Self::StaleInLockfile => "stale in lockfile",
            Self::NoLockfile => "no lockfile",
            Self::InvalidManifest => "invalid",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ConfigArtifactReport {
    pub name: String,
    pub valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipe_digest: Option<String>,
    pub lock_state: ConfigArtifactLockState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_source_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_source_present: Option<Observation<bool>>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct LockfileDriftSummary {
    pub synced: usize,
    pub drifted: usize,
    pub unlocked: usize,
    pub stale_in_lockfile: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConfigLockfileReport {
    pub path: String,
    pub present: bool,
    pub valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<u32>,
    pub drift_summary: LockfileDriftSummary,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConfigCheckReport {
    pub workspace_root: String,
    pub manifest_path: String,
    pub manifest_valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_schema_version: Option<u32>,
    pub lockfile: ConfigLockfileReport,
    pub artifacts: Vec<ConfigArtifactReport>,
    pub diagnostics: Vec<ConfigDiagnostic>,
}

/// Purely offline validation of `loom.toml` and any sibling `loom.lock` (RFC 0007 §5).
///
/// Never opens `~/.loom/store` and never touches the network.
/// Returns `(outcome, optional_terminal_error)` so `--json` callers still receive the
/// complete `ConfigCheckReport` + diagnostics in `data` when validation or `--frozen` fails.
pub fn inspect_config_check(
    opts: &ConfigCheckOptions,
    warnings: &WarningCollector,
) -> Result<(InspectionOutcome<ConfigCheckReport>, Option<LoomError>)> {
    let start_dir = match &opts.start_dir {
        Some(d) => d.clone(),
        None => std::env::current_dir()?,
    };
    let ws = discover_workspace(opts.manifest_path.as_deref(), &start_dir)?;
    let Some(ws) = ws else {
        let missing_path = opts
            .manifest_path
            .clone()
            .unwrap_or_else(|| start_dir.join("loom.toml"));
        return Err(LoomError::RecipeInvalid {
            path: missing_path,
            reason: "no `loom.toml` found in current directory or enclosing repository".to_owned(),
            help: Some("Create a `loom.toml` or pass `--manifest <path>`.".to_owned()),
        });
    };
    let Some(manifest_path) = ws.manifest_path.clone() else {
        return Err(LoomError::RecipeInvalid {
            path: ws.root_dir.join("loom.toml"),
            reason: "workspace has `loom.lock` but no `loom.toml` manifest".to_owned(),
            help: Some("Create a `loom.toml` or pass `--manifest <path>`.".to_owned()),
        });
    };

    let mut diagnostics: Vec<ConfigDiagnostic> = Vec::new();
    let raw_manifest = fs::read_to_string(&manifest_path).map_err(|e| LoomError::RecipeInvalid {
        path: manifest_path.clone(),
        reason: format!("cannot read manifest: {e}"),
        help: None,
    })?;

    // Pass 1: Collect all structural & per-artifact diagnostics in one pass.
    let manifest_schema_version = collect_manifest_diagnostics(&raw_manifest, &mut diagnostics);

    // Pass 2: Authoritative `LoomManifest::load` parity check.
    let loaded_manifest = match LoomManifest::load(&manifest_path, false) {
        Ok(m) => {
            if !diagnostics.is_empty() {
                // Defensive: should never disagree, keep diagnostics authoritative.
                None
            } else {
                Some(m)
            }
        }
        Err(err) => {
            if diagnostics.is_empty() {
                diagnostics.push(ConfigDiagnostic {
                    artifact: None,
                    field: "loom.toml".to_owned(),
                    code: "loom::recipe::invalid",
                    message: err.to_string(),
                    help: Some("Check `loom.toml` against RFC 0004 schema = 1.".to_owned()),
                });
            }
            None
        }
    };

    let manifest_valid = loaded_manifest.is_some() && diagnostics.is_empty();

    // Pass 3: Inspect sibling `loom.lock` if present.
    let lock_path = ws.root_dir.join("loom.lock");
    let lock_present = lock_path.is_file();
    let mut lock_valid = !lock_present;
    let mut lock_schema_version: Option<u32> = None;
    let mut loaded_lock: Option<LoomLock> = None;

    if lock_present {
        match LoomLock::load(&lock_path) {
            Ok(lock) => {
                lock_schema_version = Some(lock.schema);
                let mut lock_diags = validate_lockfile_details(&lock);
                if lock_diags.is_empty() {
                    lock_valid = true;
                    loaded_lock = Some(lock);
                } else {
                    lock_valid = false;
                    diagnostics.append(&mut lock_diags);
                }
            }
            Err(e) => {
                lock_valid = false;
                diagnostics.push(ConfigDiagnostic {
                    artifact: None,
                    field: "loom.lock".to_owned(),
                    code: "loom::lockfile::invalid",
                    message: e.to_string(),
                    help: Some("Run `loom lock` to regenerate `loom.lock` from `loom.toml`.".to_owned()),
                });
            }
        }
    }

    // Pass 4: Build per-artifact reports, check local `source.path` presence, compute lock drift.
    let mut artifacts: Vec<ConfigArtifactReport> = Vec::new();
    let mut drift_summary = LockfileDriftSummary::default();

    if let Some(ref manifest) = loaded_manifest {
        let mut seen_in_manifest: HashSet<&str> = HashSet::new();
        for (name, recipe) in &manifest.artifacts {
            seen_in_manifest.insert(name.as_str());
            let (local_source_path, local_source_present) = match &recipe.source {
                RecipeSource::Path { rel_path } => {
                    let check = check_local_source_contained(&manifest.project_dir, rel_path);
                    match &check {
                        Ok(true) => (
                            Some(rel_path.clone()),
                            Some(Observation::observed(true, ObservationSource::DiskWalk)),
                        ),
                        Ok(false) => {
                            let full = manifest.project_dir.join(rel_path);
                            warnings.push(LoomWarning::MissingLocalSource {
                                artifact: name.clone(),
                                path: full,
                            });
                            (
                                Some(rel_path.clone()),
                                Some(Observation::observed(false, ObservationSource::DiskWalk)),
                            )
                        }
                        Err(reason) => (
                            Some(rel_path.clone()),
                            Some(Observation::unreadable(reason.clone())),
                        ),
                    }
                }
                RecipeSource::Https { .. } => (None, None),
            };

            let lock_state = if let Some(ref lock) = loaded_lock {
                match lock.find(name) {
                    Some(locked) if locked.recipe_digest == recipe.recipe_digest => {
                        drift_summary.synced += 1;
                        ConfigArtifactLockState::Synced
                    }
                    Some(_) => {
                        drift_summary.drifted += 1;
                        ConfigArtifactLockState::LockfileDrifted
                    }
                    None => {
                        drift_summary.unlocked += 1;
                        ConfigArtifactLockState::Unlocked
                    }
                }
            } else {
                ConfigArtifactLockState::NoLockfile
            };

            artifacts.push(ConfigArtifactReport {
                name: name.clone(),
                valid: true,
                recipe_digest: Some(recipe.recipe_digest.clone()),
                lock_state,
                local_source_path,
                local_source_present,
            });
        }

        if let Some(ref lock) = loaded_lock {
            for locked in &lock.artifacts {
                if !seen_in_manifest.contains(locked.name.as_str()) {
                    drift_summary.stale_in_lockfile += 1;
                    artifacts.push(ConfigArtifactReport {
                        name: locked.name.clone(),
                        valid: true,
                        recipe_digest: Some(locked.recipe_digest.clone()),
                        lock_state: ConfigArtifactLockState::StaleInLockfile,
                        local_source_path: None,
                        local_source_present: None,
                    });
                }
            }
        }
    } else if let Ok(toml::Value::Table(root)) = toml::from_str::<toml::Value>(&raw_manifest)
        && let Some(toml::Value::Table(arts)) = root.get("artifacts")
    {
        let bad_names: HashSet<&str> = diagnostics
            .iter()
            .filter_map(|d| d.artifact.as_deref())
            .collect();
        for name in arts.keys() {
            artifacts.push(ConfigArtifactReport {
                name: name.clone(),
                valid: !bad_names.contains(name.as_str()),
                recipe_digest: None,
                lock_state: ConfigArtifactLockState::InvalidManifest,
                local_source_path: None,
                local_source_present: None,
            });
        }
    }

    artifacts.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));

    let report = ConfigCheckReport {
        workspace_root: ws.root_dir.to_string_lossy().into_owned(),
        manifest_path: manifest_path.to_string_lossy().into_owned(),
        manifest_valid,
        manifest_schema_version,
        lockfile: ConfigLockfileReport {
            path: lock_path.to_string_lossy().into_owned(),
            present: lock_present,
            valid: lock_valid,
            schema_version: lock_schema_version,
            drift_summary: drift_summary.clone(),
        },
        artifacts,
        diagnostics: diagnostics.clone(),
    };

    let terminal_err = if !manifest_valid {
        Some(LoomError::RecipeInvalid {
            path: manifest_path,
            reason: format!(
                "manifest validation failed with {} error(s)",
                diagnostics.len()
            ),
            help: Some("Fix the reported diagnostics in `loom.toml` and re-run `loom config check`.".to_owned()),
        })
    } else if lock_present && !lock_valid {
        Some(LoomError::RecipeInvalid {
            path: lock_path,
            reason: format!(
                "`loom.lock` validation failed with {} error(s)",
                diagnostics.len()
            ),
            help: Some("Run `loom lock` to regenerate `loom.lock`.".to_owned()),
        })
    } else if opts.frozen {
        if !lock_present {
            Some(LoomError::LockfileDrift {
                path: lock_path,
                reason: "`loom.lock` is missing (`--frozen` requires an up-to-date lockfile)"
                    .to_owned(),
            })
        } else if drift_summary.drifted > 0
            || drift_summary.unlocked > 0
            || drift_summary.stale_in_lockfile > 0
        {
            Some(LoomError::LockfileDrift {
                path: lock_path,
                reason: format!(
                    "`loom.lock` has drift (drifted={}, unlocked={}, stale={})",
                    drift_summary.drifted, drift_summary.unlocked, drift_summary.stale_in_lockfile
                ),
            })
        } else {
            None
        }
    } else {
        None
    };

    Ok((InspectionOutcome::new(report, warnings.drain_sorted()), terminal_err))
}

fn check_local_source_contained(
    project_dir: &Path,
    rel_path: &str,
) -> std::result::Result<bool, String> {
    let mut cur = project_dir.to_path_buf();
    for seg in rel_path.split('/') {
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "local source path `{rel_path}` traverses a symlink at `{}`",
                        cur.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(format!("cannot inspect `{}`: {e}", cur.display())),
        }
    }
    match fs::symlink_metadata(&cur) {
        Ok(meta) if meta.file_type().is_file() => Ok(true),
        Ok(_) => Err(format!(
            "local source `{rel_path}` exists but is not a regular file"
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("cannot inspect `{}`: {e}", cur.display())),
    }
}

fn validate_lockfile_details(lock: &LoomLock) -> Vec<ConfigDiagnostic> {
    let mut diags = Vec::new();
    let mut prev_name: Option<&str> = None;
    for art in &lock.artifacts {
        if let Err(e) = validate_identifier(&art.name) {
            diags.push(ConfigDiagnostic {
                artifact: Some(art.name.clone()),
                field: "loom.lock:artifact.name".to_owned(),
                code: "loom::lockfile::invalid_identifier",
                message: e.to_string(),
                help: None,
            });
        }
        if let Some(prev) = prev_name
            && prev >= art.name.as_str()
        {
            diags.push(ConfigDiagnostic {
                artifact: Some(art.name.clone()),
                field: "loom.lock:artifact".to_owned(),
                code: "loom::lockfile::unsorted_artifacts",
                message: format!("`loom.lock` artifact `{}` is out of sorted order after `{prev}`", art.name),
                help: Some("Run `loom lock` to write `loom.lock` in canonical sorted order.".to_owned()),
            });
        }
        prev_name = Some(art.name.as_str());

        if !is_prefixed_hex(&art.recipe_digest, "blake3:") {
            diags.push(ConfigDiagnostic {
                artifact: Some(art.name.clone()),
                field: "loom.lock:recipe_digest".to_owned(),
                code: "loom::lockfile::invalid_digest",
                message: format!("invalid `recipe_digest` `{}`", art.recipe_digest),
                help: None,
            });
        }
        if TreeDigest::parse_canonical(&art.output.tree_digest).is_err() {
            diags.push(ConfigDiagnostic {
                artifact: Some(art.name.clone()),
                field: "loom.lock:output.tree_digest".to_owned(),
                code: "loom::lockfile::invalid_digest",
                message: format!("invalid `output.tree_digest` `{}`", art.output.tree_digest),
                help: None,
            });
        }
        if !is_prefixed_hex(art.source.blake3(), "blake3:") {
            diags.push(ConfigDiagnostic {
                artifact: Some(art.name.clone()),
                field: "loom.lock:source.blake3".to_owned(),
                code: "loom::lockfile::invalid_digest",
                message: format!("invalid `source.blake3` `{}`", art.source.blake3()),
                help: None,
            });
        }
        if !is_prefixed_hex(art.source.sha256(), "sha256:") {
            diags.push(ConfigDiagnostic {
                artifact: Some(art.name.clone()),
                field: "loom.lock:source.sha256".to_owned(),
                code: "loom::lockfile::invalid_digest",
                message: format!("invalid `source.sha256` `{}`", art.source.sha256()),
                help: None,
            });
        }
        if art.platforms.is_empty() {
            diags.push(ConfigDiagnostic {
                artifact: Some(art.name.clone()),
                field: "loom.lock:platforms".to_owned(),
                code: "loom::lockfile::empty_platforms",
                message: format!("artifact `{}` in `loom.lock` has empty `platforms`", art.name),
                help: None,
            });
        } else {
            let mut seen_p = HashSet::new();
            for &p in &art.platforms {
                if !seen_p.insert(p) {
                    diags.push(ConfigDiagnostic {
                        artifact: Some(art.name.clone()),
                        field: "loom.lock:platforms".to_owned(),
                        code: "loom::lockfile::duplicate_platform",
                        message: format!(
                            "artifact `{}` in `loom.lock` lists duplicate platform `{}`",
                            art.name,
                            p.as_str()
                        ),
                        help: None,
                    });
                }
            }
        }
        if art.pipeline.steps.is_empty() {
            diags.push(ConfigDiagnostic {
                artifact: Some(art.name.clone()),
                field: "loom.lock:pipeline.steps".to_owned(),
                code: "loom::lockfile::empty_pipeline",
                message: format!(
                    "artifact `{}` in `loom.lock` has empty `pipeline.steps`",
                    art.name
                ),
                help: None,
            });
        }
        if art.pipeline.adapter_version != ADAPTER_VERSION_V1 {
            diags.push(ConfigDiagnostic {
                artifact: Some(art.name.clone()),
                field: "loom.lock:pipeline.adapter_version".to_owned(),
                code: "loom::lockfile::unsupported_version",
                message: format!(
                    "unsupported adapter_version {} (expected {ADAPTER_VERSION_V1})",
                    art.pipeline.adapter_version
                ),
                help: None,
            });
        }
    }
    diags
}

fn is_prefixed_hex(s: &str, prefix: &str) -> bool {
    let Some(hex) = s.strip_prefix(prefix) else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Multi-diagnostic manifest validator matching `LoomManifest::load` rules while reporting
/// all errors across all artifacts in a single pass.
fn collect_manifest_diagnostics(raw: &str, diags: &mut Vec<ConfigDiagnostic>) -> Option<u32> {
    let val: toml::Value = match toml::from_str(raw) {
        Ok(v) => v,
        Err(e) => {
            diags.push(ConfigDiagnostic {
                artifact: None,
                field: "loom.toml".to_owned(),
                code: "loom::recipe::toml_syntax",
                message: format!("TOML syntax error: {e}"),
                help: Some("Fix the TOML syntax error in `loom.toml`.".to_owned()),
            });
            return None;
        }
    };
    let Some(root) = val.as_table() else {
        diags.push(ConfigDiagnostic {
            artifact: None,
            field: "loom.toml".to_owned(),
            code: "loom::recipe::invalid",
            message: "manifest root must be a TOML table".to_owned(),
            help: None,
        });
        return None;
    };

    for key in root.keys() {
        if key != "schema" && key != "artifacts" {
            diags.push(ConfigDiagnostic {
                artifact: None,
                field: key.clone(),
                code: "loom::recipe::unknown_field",
                message: format!("unknown top-level field `{key}` (only `schema` and `artifacts` are allowed)"),
                help: None,
            });
        }
    }

    let schema_ver = match root.get("schema") {
        Some(toml::Value::Integer(n)) if *n == i64::from(RECIPE_SCHEMA_V1) => Some(RECIPE_SCHEMA_V1),
        Some(toml::Value::Integer(n)) => {
            let v = u32::try_from(*n).ok();
            diags.push(ConfigDiagnostic {
                artifact: None,
                field: "schema".to_owned(),
                code: "loom::recipe::unsupported_schema",
                message: format!("unsupported manifest schema version {n} (expected {RECIPE_SCHEMA_V1})"),
                help: Some("Set `schema = 1` or upgrade Loom.".to_owned()),
            });
            v
        }
        Some(_) => {
            diags.push(ConfigDiagnostic {
                artifact: None,
                field: "schema".to_owned(),
                code: "loom::recipe::invalid_type",
                message: "`schema` must be integer `1`".to_owned(),
                help: None,
            });
            None
        }
        None => {
            diags.push(ConfigDiagnostic {
                artifact: None,
                field: "schema".to_owned(),
                code: "loom::recipe::missing_field",
                message: "missing required top-level `schema = 1`".to_owned(),
                help: None,
            });
            None
        }
    };

    let Some(arts_val) = root.get("artifacts") else {
        diags.push(ConfigDiagnostic {
            artifact: None,
            field: "artifacts".to_owned(),
            code: "loom::recipe::empty_artifacts",
            message: "manifest defines zero `[artifacts.<name>]` entries".to_owned(),
            help: None,
        });
        return schema_ver;
    };
    let Some(arts) = arts_val.as_table() else {
        diags.push(ConfigDiagnostic {
            artifact: None,
            field: "artifacts".to_owned(),
            code: "loom::recipe::invalid_type",
            message: "`artifacts` must be a table of `[artifacts.<name>]` entries".to_owned(),
            help: None,
        });
        return schema_ver;
    };
    if arts.is_empty() {
        diags.push(ConfigDiagnostic {
            artifact: None,
            field: "artifacts".to_owned(),
            code: "loom::recipe::empty_artifacts",
            message: "manifest defines zero `[artifacts.<name>]` entries".to_owned(),
            help: None,
        });
        return schema_ver;
    }

    for (name, art_val) in arts {
        if let Err(e) = validate_identifier(name) {
            diags.push(ConfigDiagnostic {
                artifact: Some(name.clone()),
                field: format!("artifacts.{name}"),
                code: "loom::recipe::invalid_identifier",
                message: format!("invalid artifact name `{name}`: {e}"),
                help: None,
            });
        }
        let Some(tbl) = art_val.as_table() else {
            diags.push(ConfigDiagnostic {
                artifact: Some(name.clone()),
                field: format!("artifacts.{name}"),
                code: "loom::recipe::invalid_type",
                message: format!("`artifacts.{name}` must be a table"),
                help: None,
            });
            continue;
        };
        for key in tbl.keys() {
            if !matches!(key.as_str(), "platforms" | "source" | "transforms") {
                diags.push(ConfigDiagnostic {
                    artifact: Some(name.clone()),
                    field: format!("artifacts.{name}.{key}"),
                    code: "loom::recipe::unknown_field",
                    message: format!("unknown field `{key}` on artifact `{name}`"),
                    help: None,
                });
            }
        }
        if let Some(p_val) = tbl.get("platforms") {
            validate_platforms_value(name, p_val, diags);
        }
        match tbl.get("source") {
            Some(s_val) => validate_source_value(name, s_val, diags),
            None => diags.push(ConfigDiagnostic {
                artifact: Some(name.clone()),
                field: format!("artifacts.{name}.source"),
                code: "loom::recipe::missing_field",
                message: format!("artifact `{name}` is missing required `source` table"),
                help: None,
            }),
        }
        match tbl.get("transforms") {
            Some(t_val) => validate_transforms_value(name, t_val, diags),
            None => diags.push(ConfigDiagnostic {
                artifact: Some(name.clone()),
                field: format!("artifacts.{name}.transforms"),
                code: "loom::recipe::missing_field",
                message: format!("artifact `{name}` is missing required `transforms` array"),
                help: None,
            }),
        }
    }

    schema_ver
}

fn validate_platforms_value(artifact: &str, val: &toml::Value, diags: &mut Vec<ConfigDiagnostic>) {
    let Some(arr) = val.as_array() else {
        diags.push(ConfigDiagnostic {
            artifact: Some(artifact.to_owned()),
            field: format!("artifacts.{artifact}.platforms"),
            code: "loom::recipe::invalid_type",
            message: "`platforms` must be a non-empty array of `\"linux\" | \"macos\" | \"windows\"`".to_owned(),
            help: None,
        });
        return;
    };
    if arr.is_empty() {
        diags.push(ConfigDiagnostic {
            artifact: Some(artifact.to_owned()),
            field: format!("artifacts.{artifact}.platforms"),
            code: "loom::recipe::empty_platforms",
            message: format!("artifact `{artifact}` has empty `platforms` array"),
            help: None,
        });
        return;
    }
    let mut seen: HashSet<&str> = HashSet::new();
    for item in arr {
        let Some(s) = item.as_str() else {
            diags.push(ConfigDiagnostic {
                artifact: Some(artifact.to_owned()),
                field: format!("artifacts.{artifact}.platforms"),
                code: "loom::recipe::invalid_platform",
                message: "platform entry must be a string (`linux`, `macos`, or `windows`)".to_owned(),
                help: None,
            });
            continue;
        };
        if !matches!(s, "linux" | "macos" | "windows") {
            diags.push(ConfigDiagnostic {
                artifact: Some(artifact.to_owned()),
                field: format!("artifacts.{artifact}.platforms"),
                code: "loom::recipe::invalid_platform",
                message: format!("unknown platform `{s}` (expected `linux`, `macos`, or `windows`)"),
                help: None,
            });
        } else if !seen.insert(s) {
            diags.push(ConfigDiagnostic {
                artifact: Some(artifact.to_owned()),
                field: format!("artifacts.{artifact}.platforms"),
                code: "loom::recipe::duplicate_platform",
                message: format!("artifact `{artifact}` lists duplicate platform `{s}`"),
                help: None,
            });
        }
    }
}

fn validate_source_value(artifact: &str, val: &toml::Value, diags: &mut Vec<ConfigDiagnostic>) {
    let Some(tbl) = val.as_table() else {
        diags.push(ConfigDiagnostic {
            artifact: Some(artifact.to_owned()),
            field: format!("artifacts.{artifact}.source"),
            code: "loom::recipe::invalid_type",
            message: "`source` must be a table with either `{ url, sha256? }` or `{ path }`".to_owned(),
            help: None,
        });
        return;
    };
    let has_url = tbl.contains_key("url");
    let has_path = tbl.contains_key("path");
    if has_url && has_path {
        diags.push(ConfigDiagnostic {
            artifact: Some(artifact.to_owned()),
            field: format!("artifacts.{artifact}.source"),
            code: "loom::recipe::invalid_source",
            message: "`source` cannot specify both `url` and `path`".to_owned(),
            help: None,
        });
        return;
    }
    if has_url {
        for key in tbl.keys() {
            if key != "url" && key != "sha256" {
                diags.push(ConfigDiagnostic {
                    artifact: Some(artifact.to_owned()),
                    field: format!("artifacts.{artifact}.source.{key}"),
                    code: "loom::recipe::unknown_field",
                    message: format!("unknown field `{key}` in HTTPS `source`"),
                    help: None,
                });
            }
        }
        match tbl.get("url").and_then(toml::Value::as_str) {
            Some(url) if url.starts_with("https://") => {}
            Some(url) => diags.push(ConfigDiagnostic {
                artifact: Some(artifact.to_owned()),
                field: format!("artifacts.{artifact}.source.url"),
                code: "loom::recipe::invalid_url",
                message: format!("artifact `{artifact}` URL `{url}` must use `https://`"),
                help: Some("Plain `http://` URLs are rejected to prevent downgrade/tampering.".to_owned()),
            }),
            None => diags.push(ConfigDiagnostic {
                artifact: Some(artifact.to_owned()),
                field: format!("artifacts.{artifact}.source.url"),
                code: "loom::recipe::invalid_type",
                message: "`source.url` must be a string".to_owned(),
                help: None,
            }),
        }
        if let Some(sha_val) = tbl.get("sha256") {
            match sha_val.as_str() {
                Some(raw) => {
                    let hex = raw.strip_prefix("sha256:").unwrap_or(raw);
                    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                        diags.push(ConfigDiagnostic {
                            artifact: Some(artifact.to_owned()),
                            field: format!("artifacts.{artifact}.source.sha256"),
                            code: "loom::recipe::invalid_sha256",
                            message: format!(
                                "artifact `{artifact}` has invalid `sha256` checksum `{raw}` (expected 64 hex chars)"
                            ),
                            help: None,
                        });
                    }
                }
                None => diags.push(ConfigDiagnostic {
                    artifact: Some(artifact.to_owned()),
                    field: format!("artifacts.{artifact}.source.sha256"),
                    code: "loom::recipe::invalid_type",
                    message: "`source.sha256` must be a string".to_owned(),
                    help: None,
                }),
            }
        }
    } else if has_path {
        for key in tbl.keys() {
            if key != "path" {
                diags.push(ConfigDiagnostic {
                    artifact: Some(artifact.to_owned()),
                    field: format!("artifacts.{artifact}.source.{key}"),
                    code: "loom::recipe::unknown_field",
                    message: format!("unknown field `{key}` in local `path` source"),
                    help: None,
                });
            }
        }
        match tbl.get("path").and_then(toml::Value::as_str) {
            Some(raw) => {
                let bytes = raw.as_bytes();
                let bad_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
                let has_dotdot = raw.split('/').any(|seg| seg == "..");
                let empty_norm = raw.split('/').all(|seg| seg.is_empty() || seg == ".");
                if raw.is_empty()
                    || raw.contains('\0')
                    || raw.contains('\\')
                    || raw.starts_with('/')
                    || bad_drive
                    || has_dotdot
                    || empty_norm
                {
                    diags.push(ConfigDiagnostic {
                        artifact: Some(artifact.to_owned()),
                        field: format!("artifacts.{artifact}.source.path"),
                        code: "loom::recipe::invalid_path",
                        message: format!(
                            "artifact `{artifact}` local path `{raw}` must be a project-relative POSIX path without `..` traversal"
                        ),
                        help: None,
                    });
                }
            }
            None => diags.push(ConfigDiagnostic {
                artifact: Some(artifact.to_owned()),
                field: format!("artifacts.{artifact}.source.path"),
                code: "loom::recipe::invalid_type",
                message: "`source.path` must be a string".to_owned(),
                help: None,
            }),
        }
    } else {
        diags.push(ConfigDiagnostic {
            artifact: Some(artifact.to_owned()),
            field: format!("artifacts.{artifact}.source"),
            code: "loom::recipe::invalid_source",
            message: "`source` must contain either `url` or `path`".to_owned(),
            help: None,
        });
    }
}

fn validate_transforms_value(
    artifact: &str,
    val: &toml::Value,
    diags: &mut Vec<ConfigDiagnostic>,
) {
    let Some(arr) = val.as_array() else {
        diags.push(ConfigDiagnostic {
            artifact: Some(artifact.to_owned()),
            field: format!("artifacts.{artifact}.transforms"),
            code: "loom::recipe::invalid_type",
            message: "`transforms` must be a non-empty array of transform tables".to_owned(),
            help: None,
        });
        return;
    };
    if arr.is_empty() {
        diags.push(ConfigDiagnostic {
            artifact: Some(artifact.to_owned()),
            field: format!("artifacts.{artifact}.transforms"),
            code: "loom::recipe::empty_transforms",
            message: format!("artifact `{artifact}` must specify at least one unpack transform"),
            help: None,
        });
        return;
    }

    let mut phase: u8 = 0; // 0 = decompress, 1 = unpack, 2 = tree
    let mut has_comp = false;
    let mut unpack_kind: Option<&str> = None;
    let mut seen_subpath = false;

    for (idx, step) in arr.iter().enumerate() {
        let field = format!("artifacts.{artifact}.transforms[{idx}]");
        let Some(tbl) = step.as_table() else {
            diags.push(ConfigDiagnostic {
                artifact: Some(artifact.to_owned()),
                field,
                code: "loom::recipe::invalid_type",
                message: "transform step must be a table with an `op` field".to_owned(),
                help: None,
            });
            continue;
        };
        let Some(op) = tbl.get("op").and_then(toml::Value::as_str) else {
            diags.push(ConfigDiagnostic {
                artifact: Some(artifact.to_owned()),
                field,
                code: "loom::recipe::missing_op",
                message: "transform step is missing string field `op`".to_owned(),
                help: None,
            });
            continue;
        };
        match op {
            "gunzip" | "unzstd" => {
                check_allowed_keys(artifact, &field, tbl, &["op"], diags);
                if phase > 0 {
                    diags.push(ConfigDiagnostic {
                        artifact: Some(artifact.to_owned()),
                        field,
                        code: "loom::recipe::invalid_transform_order",
                        message: format!("artifact `{artifact}`: decompression (`{op}`) must appear before unpack/tree steps"),
                        help: None,
                    });
                } else if has_comp {
                    diags.push(ConfigDiagnostic {
                        artifact: Some(artifact.to_owned()),
                        field,
                        code: "loom::recipe::invalid_transform_order",
                        message: format!("artifact `{artifact}`: chained decompressors are forbidden in v1"),
                        help: None,
                    });
                } else {
                    has_comp = true;
                }
            }
            "raw" => {
                check_allowed_keys(artifact, &field, tbl, &["op", "filename", "executable"], diags);
                if phase >= 1 {
                    diags.push(ConfigDiagnostic {
                        artifact: Some(artifact.to_owned()),
                        field: field.clone(),
                        code: "loom::recipe::invalid_transform_order",
                        message: format!("artifact `{artifact}`: exactly one unpack step is allowed"),
                        help: None,
                    });
                }
                match tbl.get("filename").and_then(toml::Value::as_str) {
                    Some(fname) => {
                        if let Err(e) = validate_tier_a_name(fname) {
                            diags.push(ConfigDiagnostic {
                                artifact: Some(artifact.to_owned()),
                                field: format!("{field}.filename"),
                                code: "loom::recipe::invalid_filename",
                                message: format!("artifact `{artifact}` raw filename `{fname}`: {e}"),
                                help: None,
                            });
                        }
                    }
                    None => diags.push(ConfigDiagnostic {
                        artifact: Some(artifact.to_owned()),
                        field: format!("{field}.filename"),
                        code: "loom::recipe::missing_field",
                        message: "`raw` transform requires string `filename`".to_owned(),
                        help: None,
                    }),
                }
                if let Some(ex) = tbl.get("executable")
                    && !ex.is_bool()
                {
                    diags.push(ConfigDiagnostic {
                        artifact: Some(artifact.to_owned()),
                        field: format!("{field}.executable"),
                        code: "loom::recipe::invalid_type",
                        message: "`raw.executable` must be a boolean".to_owned(),
                        help: None,
                    });
                }
                unpack_kind = Some("raw");
                phase = 1;
            }
            "untar" => {
                check_allowed_keys(artifact, &field, tbl, &["op"], diags);
                if phase >= 1 {
                    diags.push(ConfigDiagnostic {
                        artifact: Some(artifact.to_owned()),
                        field,
                        code: "loom::recipe::invalid_transform_order",
                        message: format!("artifact `{artifact}`: exactly one unpack step is allowed"),
                        help: None,
                    });
                }
                unpack_kind = Some("untar");
                phase = 1;
            }
            "unzip" => {
                check_allowed_keys(artifact, &field, tbl, &["op"], diags);
                if phase >= 1 {
                    diags.push(ConfigDiagnostic {
                        artifact: Some(artifact.to_owned()),
                        field: field.clone(),
                        code: "loom::recipe::invalid_transform_order",
                        message: format!("artifact `{artifact}`: exactly one unpack step is allowed"),
                        help: None,
                    });
                }
                if has_comp {
                    diags.push(ConfigDiagnostic {
                        artifact: Some(artifact.to_owned()),
                        field,
                        code: "loom::recipe::invalid_transform_order",
                        message: format!("artifact `{artifact}`: `unzip` may not follow a streaming decompressor"),
                        help: None,
                    });
                }
                unpack_kind = Some("unzip");
                phase = 1;
            }
            "strip_prefix" => {
                check_allowed_keys(artifact, &field, tbl, &["op", "prefix"], diags);
                if phase == 0 {
                    diags.push(ConfigDiagnostic {
                        artifact: Some(artifact.to_owned()),
                        field: field.clone(),
                        code: "loom::recipe::invalid_transform_order",
                        message: format!("artifact `{artifact}`: `strip_prefix` must follow `untar` or `unzip`"),
                        help: None,
                    });
                } else if unpack_kind == Some("raw") {
                    diags.push(ConfigDiagnostic {
                        artifact: Some(artifact.to_owned()),
                        field: field.clone(),
                        code: "loom::recipe::invalid_transform_order",
                        message: format!("artifact `{artifact}`: `strip_prefix` is not valid after `raw`"),
                        help: None,
                    });
                } else if seen_subpath {
                    diags.push(ConfigDiagnostic {
                        artifact: Some(artifact.to_owned()),
                        field: field.clone(),
                        code: "loom::recipe::invalid_transform_order",
                        message: format!("artifact `{artifact}`: `strip_prefix` must appear before `subpath`"),
                        help: Some("Place `strip_prefix` before `subpath` in `transforms`.".to_owned()),
                    });
                }
                match tbl.get("prefix").and_then(toml::Value::as_str) {
                    Some(raw_p) => validate_rel_tree_segments_diag(artifact, &format!("{field}.prefix"), raw_p, diags),
                    None => diags.push(ConfigDiagnostic {
                        artifact: Some(artifact.to_owned()),
                        field: format!("{field}.prefix"),
                        code: "loom::recipe::missing_field",
                        message: "`strip_prefix` requires string `prefix`".to_owned(),
                        help: None,
                    }),
                }
                phase = 2;
            }
            "subpath" => {
                check_allowed_keys(artifact, &field, tbl, &["op", "path"], diags);
                if phase == 0 {
                    diags.push(ConfigDiagnostic {
                        artifact: Some(artifact.to_owned()),
                        field: field.clone(),
                        code: "loom::recipe::invalid_transform_order",
                        message: format!("artifact `{artifact}`: `subpath` must follow `untar` or `unzip`"),
                        help: None,
                    });
                } else if unpack_kind == Some("raw") {
                    diags.push(ConfigDiagnostic {
                        artifact: Some(artifact.to_owned()),
                        field: field.clone(),
                        code: "loom::recipe::invalid_transform_order",
                        message: format!("artifact `{artifact}`: `subpath` is not valid after `raw`"),
                        help: None,
                    });
                }
                match tbl.get("path").and_then(toml::Value::as_str) {
                    Some(raw_p) => validate_rel_tree_segments_diag(artifact, &format!("{field}.path"), raw_p, diags),
                    None => diags.push(ConfigDiagnostic {
                        artifact: Some(artifact.to_owned()),
                        field: format!("{field}.path"),
                        code: "loom::recipe::missing_field",
                        message: "`subpath` requires string `path`".to_owned(),
                        help: None,
                    }),
                }
                seen_subpath = true;
                phase = 2;
            }
            other => {
                diags.push(ConfigDiagnostic {
                    artifact: Some(artifact.to_owned()),
                    field,
                    code: "loom::recipe::unknown_op",
                    message: format!("unknown transform op `{other}`"),
                    help: Some("Valid ops: `gunzip`, `unzstd`, `raw`, `untar`, `unzip`, `strip_prefix`, `subpath`.".to_owned()),
                });
            }
        }
    }

    if unpack_kind.is_none() {
        diags.push(ConfigDiagnostic {
            artifact: Some(artifact.to_owned()),
            field: format!("artifacts.{artifact}.transforms"),
            code: "loom::recipe::missing_unpack",
            message: format!("artifact `{artifact}`: missing required unpack step (`raw`, `untar`, or `unzip`)"),
            help: None,
        });
    }
}

fn check_allowed_keys(
    artifact: &str,
    field: &str,
    tbl: &toml::map::Map<String, toml::Value>,
    allowed: &[&str],
    diags: &mut Vec<ConfigDiagnostic>,
) {
    for key in tbl.keys() {
        if !allowed.contains(&key.as_str()) {
            diags.push(ConfigDiagnostic {
                artifact: Some(artifact.to_owned()),
                field: format!("{field}.{key}"),
                code: "loom::recipe::unknown_field",
                message: format!("unknown field `{key}` in transform step"),
                help: None,
            });
        }
    }
}

fn validate_rel_tree_segments_diag(
    artifact: &str,
    field: &str,
    raw: &str,
    diags: &mut Vec<ConfigDiagnostic>,
) {
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.contains('\\')
        || raw.contains('\0')
    {
        diags.push(ConfigDiagnostic {
            artifact: Some(artifact.to_owned()),
            field: field.to_owned(),
            code: "loom::recipe::invalid_transform_path",
            message: format!(
                "artifact `{artifact}` transform path `{raw}` must be a normalized relative path without leading/trailing `/`"
            ),
            help: None,
        });
        return;
    }
    for seg in raw.split('/') {
        if let Err(e) = validate_tier_a_name(seg) {
            diags.push(ConfigDiagnostic {
                artifact: Some(artifact.to_owned()),
                field: field.to_owned(),
                code: "loom::recipe::invalid_transform_path",
                message: format!("artifact `{artifact}` transform segment `{seg}`: {e}"),
                help: None,
            });
        }
    }
}

// ============================================================================
// `loom config schema` (RFC 0007 §5 — Draft 2020-12 JSON Schema)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigSchemaTarget {
    Manifest,
    Lock,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConfigSchemaReport {
    pub target: ConfigSchemaTarget,
    pub manifest_schema_version: u32,
    pub json_schema: Value,
}

pub fn build_config_schema(target: ConfigSchemaTarget) -> Value {
    match target {
        ConfigSchemaTarget::Manifest => build_manifest_schema_v1(),
        ConfigSchemaTarget::Lock => build_lock_schema_v1(),
    }
}

fn identifier_schema() -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "maxLength": 128,
        "pattern": "^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$",
        "not": {
            "anyOf": [
                { "enum": ["blake3", "b3", "pin", "lock"] },
                { "pattern": "^snap_" },
                { "pattern": "^[0-9a-fA-F]{64}$" }
            ]
        }
    })
}

fn build_manifest_schema_v1() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://openloom.dev/schemas/loom.toml.v1.schema.json",
        "title": "Loom Manifest (loom.toml, schema = 1)",
        "description": "Declarative artifact recipe manifest for Loom (RFC 0004).",
        "type": "object",
        "additionalProperties": false,
        "required": ["schema", "artifacts"],
        "properties": {
            "schema": {
                "type": "integer",
                "const": 1,
                "description": "Manifest schema version (currently 1)."
            },
            "artifacts": {
                "type": "object",
                "minProperties": 1,
                "propertyNames": identifier_schema(),
                "additionalProperties": { "$ref": "#/$defs/artifact" }
            }
        },
        "$defs": {
            "platform": {
                "type": "string",
                "enum": ["linux", "macos", "windows"]
            },
            "relativePosixPath": {
                "type": "string",
                "minLength": 1,
                "pattern": "^[^/\\\\\\u0000][^\\\\\\u0000]*$",
                "not": {
                    "anyOf": [
                        { "pattern": "^[A-Za-z]:" },
                        { "pattern": "(^|/)\\.\\.(/|$)" },
                        { "pattern": "^\\.(/\\.)*/?$" }
                    ]
                }
            },
            "normalizedTreePath": {
                "type": "string",
                "minLength": 1,
                "pattern": "^[^/\\\\\\u0000]+(?:/[^/\\\\\\u0000]+)*$",
                "not": {
                    "pattern": "(^|/)\\.{1,2}(/|$)"
                }
            },
            "sourceHttps": {
                "type": "object",
                "additionalProperties": false,
                "required": ["url"],
                "properties": {
                    "url": {
                        "type": "string",
                        "pattern": "^https://.+",
                        "description": "HTTPS URL for the upstream archive or raw binary."
                    },
                    "sha256": {
                        "type": "string",
                        "pattern": "^(sha256:)?[0-9a-fA-F]{64}$",
                        "description": "Optional expected SHA-256 hex checksum."
                    }
                }
            },
            "sourcePath": {
                "type": "object",
                "additionalProperties": false,
                "required": ["path"],
                "properties": {
                    "path": {
                        "$ref": "#/$defs/relativePosixPath",
                        "description": "Project-relative POSIX path to a local archive or file."
                    }
                }
            },
            "transform": {
                "oneOf": [
                    {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["op"],
                        "properties": {
                            "op": { "enum": ["gunzip", "unzstd", "untar", "unzip"] }
                        }
                    },
                    {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["op", "filename"],
                        "properties": {
                            "op": { "const": "raw" },
                            "filename": {
                                "type": "string",
                                "minLength": 1,
                                "pattern": "^[^/\\\\\\u0000]+$",
                                "not": { "enum": [".", ".."] }
                            },
                            "executable": {
                                "type": "boolean",
                                "default": false
                            }
                        }
                    },
                    {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["op", "prefix"],
                        "properties": {
                            "op": { "const": "strip_prefix" },
                            "prefix": { "$ref": "#/$defs/normalizedTreePath" }
                        }
                    },
                    {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["op", "path"],
                        "properties": {
                            "op": { "const": "subpath" },
                            "path": { "$ref": "#/$defs/normalizedTreePath" }
                        }
                    }
                ]
            },
            "artifact": {
                "type": "object",
                "additionalProperties": false,
                "required": ["source", "transforms"],
                "properties": {
                    "platforms": {
                        "type": "array",
                        "minItems": 1,
                        "uniqueItems": true,
                        "items": { "$ref": "#/$defs/platform" },
                        "description": "Target platforms checked for portability compatibility (defaults to all three)."
                    },
                    "source": {
                        "oneOf": [
                            { "$ref": "#/$defs/sourceHttps" },
                            { "$ref": "#/$defs/sourcePath" }
                        ]
                    },
                    "transforms": {
                        "type": "array",
                        "minItems": 1,
                        "items": { "$ref": "#/$defs/transform" },
                        "description": "Ordered pipeline: optional decompressor (`gunzip`|`unzstd`), exact unpack (`raw`|`untar`|`unzip`), optional `strip_prefix`*, optional `subpath`*."
                    }
                }
            }
        }
    })
}

fn build_lock_schema_v1() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://openloom.dev/schemas/loom.lock.v1.schema.json",
        "title": "Loom Lockfile (loom.lock, schema = 1)",
        "description": "Generated lockfile pinning resolved upstream sources and canonical RFC 0001 TreeDigests (RFC 0004).",
        "type": "object",
        "additionalProperties": false,
        "required": ["schema"],
        "properties": {
            "schema": {
                "type": "integer",
                "const": 1
            },
            "artifact": {
                "type": "array",
                "items": { "$ref": "#/$defs/lockedArtifact" }
            }
        },
        "$defs": {
            "blake3Digest": {
                "type": "string",
                "pattern": "^blake3:[0-9a-f]{64}$"
            },
            "sha256Digest": {
                "type": "string",
                "pattern": "^sha256:[0-9a-f]{64}$"
            },
            "lockedSourceHttps": {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind", "url", "size", "blake3", "sha256"],
                "properties": {
                    "kind": { "const": "https" },
                    "url": { "type": "string", "pattern": "^https://.+" },
                    "size": { "type": "integer", "minimum": 0 },
                    "blake3": { "$ref": "#/$defs/blake3Digest" },
                    "sha256": { "$ref": "#/$defs/sha256Digest" }
                }
            },
            "lockedSourcePath": {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind", "path", "size", "blake3", "sha256"],
                "properties": {
                    "kind": { "const": "path" },
                    "path": { "type": "string", "minLength": 1 },
                    "size": { "type": "integer", "minimum": 0 },
                    "blake3": { "$ref": "#/$defs/blake3Digest" },
                    "sha256": { "$ref": "#/$defs/sha256Digest" }
                }
            },
            "lockedStep": {
                "type": "object",
                "additionalProperties": false,
                "required": ["op", "version"],
                "properties": {
                    "op": { "enum": ["gunzip", "unzstd", "raw", "untar", "unzip", "strip_prefix", "subpath"] },
                    "version": { "type": "integer", "const": 1 },
                    "filename": { "type": "string" },
                    "executable": { "type": "boolean" },
                    "prefix": { "type": "string" },
                    "path": { "type": "string" }
                }
            },
            "lockedArtifact": {
                "type": "object",
                "additionalProperties": false,
                "required": ["name", "recipe_digest", "platforms", "source", "pipeline", "output", "portability"],
                "properties": {
                    "name": identifier_schema(),
                    "recipe_digest": { "$ref": "#/$defs/blake3Digest" },
                    "platforms": {
                        "type": "array",
                        "minItems": 1,
                        "uniqueItems": true,
                        "items": { "enum": ["linux", "macos", "windows"] }
                    },
                    "source": {
                        "oneOf": [
                            { "$ref": "#/$defs/lockedSourceHttps" },
                            { "$ref": "#/$defs/lockedSourcePath" }
                        ]
                    },
                    "pipeline": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["adapter_version", "steps"],
                        "properties": {
                            "adapter_version": { "type": "integer", "const": 1 },
                            "steps": {
                                "type": "array",
                                "minItems": 1,
                                "items": { "$ref": "#/$defs/lockedStep" }
                            }
                        }
                    },
                    "output": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["wire_version", "tree_digest"],
                        "properties": {
                            "wire_version": { "type": "integer", "const": 1 },
                            "tree_digest": { "$ref": "#/$defs/blake3Digest" }
                        }
                    },
                    "portability": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": [
                            "windows_invalid_names",
                            "case_collisions",
                            "unicode_normalization_collisions",
                            "has_symlinks"
                        ],
                        "properties": {
                            "windows_invalid_names": { "type": "boolean" },
                            "case_collisions": { "type": "boolean" },
                            "unicode_normalization_collisions": { "type": "boolean" },
                            "has_symlinks": { "type": "boolean" }
                        }
                    }
                }
            }
        }
    })
}

/// Inspect `loom config schema` returning an `InspectionOutcome<ConfigSchemaReport>`.
pub fn inspect_config_schema(
    target: ConfigSchemaTarget,
) -> InspectionOutcome<ConfigSchemaReport> {
    let json_schema = build_config_schema(target);
    InspectionOutcome::new(
        ConfigSchemaReport {
            target,
            manifest_schema_version: RECIPE_SCHEMA_V1,
            json_schema,
        },
        Vec::new(),
    )
}

/// Helper to summarize a `BTreeMap` of config diagnostics count by artifact (used in tests/rendering).
pub fn group_diagnostics_by_artifact(
    diags: &[ConfigDiagnostic],
) -> BTreeMap<Option<String>, Vec<&ConfigDiagnostic>> {
    let mut map: BTreeMap<Option<String>, Vec<&ConfigDiagnostic>> = BTreeMap::new();
    for d in diags {
        map.entry(d.artifact.clone()).or_default().push(d);
    }
    map
}
