use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anstyle::{AnsiColor, Style};
use clap::{Parser, Subcommand, builder::Styles};
use serde::Serialize;

use loom::accounting::{
    AnalysisOptions, DEFAULT_MAX_INCIDENCE_COLUMNS, RetentionAnalysis, format_age_secs,
};
use loom::catalog::{StorePaths, rebuild_catalog, unix_now};
use loom::config_cmd::{
    ConfigCheckOptions, ConfigCheckReport, ConfigSchemaTarget, inspect_config_check,
    inspect_config_schema,
};
use loom::diag::{WarningCollector, install_default_warning_handler};
use loom::error::LoomError;
use loom::inspect::{
    JsonEnvelope, ObservationStatus, StatusOptions, StatusScope, inspect_gc_with_what_if,
    inspect_recover, inspect_status, inspect_unpin, inspect_verify,
};
use loom::journal::SwapStrategy;
use loom::ops::{
    CheckoutOptions, checkout, ingest_directory_with_reason, pin_artifact_with_reason,
};
use loom::recipe::{LockedSource, format_bytes, parse_byte_size};
use loom::retention::{
    FetchOptions, GcOptions, LockOptions, fetch_manifest, lock_manifest,
};
use loom::sync::{SyncOptions, sync_directory};
use loom::tree_inspect::{
    ArtifactInspectReport, ChunkReuseStatus, DiffChangeKind, DiffOptions, DiffReport,
    InspectOptions, LsOptions, LsReport, inspect_artifact, inspect_diff, inspect_ls,
};
use loom::tui::run_interactive_cleanup_preview;

const ROOT_HELP_TEMPLATE: &str = "\
{about-with-newline}
{usage-heading} {usage}

Everyday:
  checkout      Materialize an artifact (or subtree) as ordinary independent files
  status        Inspect pins, project workspaces, and store disk usage (alias: cache)
  fetch         Pre-populate the local store from `loom.lock` without checking out
  lock          Resolve `loom.toml`, check declared `platforms`, and write `loom.lock`

Inspect & Compare:
  inspect       Inspect identity, provenance, portability, and accounting of an artifact
  ls            List entries in a stored artifact directory or subtree without checkout
  diff          Compare two stored artifacts or a live local directory (zero blob reads)
  config        Validate `loom.toml` / `loom.lock` offline or emit JSON Schema

Local Snapshots & Sync:
  ingest        Copy a local directory into the chunk store
  sync          Replace a local directory with independent copies backed by the store
  pin           Protect a snapshot, tree, or locked artifact from automatic eviction
  unpin         Remove an explicit pin so unshared chunks can be collected

Store Health & Maintenance:
  verify        Verify catalog objects, chunk blobs, and `.meta` exports against BLAKE3
  gc            Prune stale lockfile entries and collect over-budget cache chunks
  recover       Inspect or finish interrupted `loom sync` operations
  catalog       Catalog maintenance operations (`catalog rebuild`)

{options}";

fn cli_styles() -> Styles {
    Styles::styled()
        .header(Style::new().bold().fg_color(Some(AnsiColor::Cyan.into())))
        .usage(Style::new().bold().fg_color(Some(AnsiColor::Cyan.into())))
        .literal(Style::new().bold().fg_color(Some(AnsiColor::Green.into())))
        .placeholder(Style::new().fg_color(Some(AnsiColor::Yellow.into())))
}

fn describe_swap_strategy(strategy: SwapStrategy) -> &'static str {
    match strategy {
        SwapStrategy::AtomicExchange => "atomic directory swap",
        SwapStrategy::TwoRenamePosix => "two-step POSIX rename",
        SwapStrategy::TwoRenameWindows => "two-step Windows rename",
    }
}

#[derive(Parser)]
#[command(
    name = "loom",
    version,
    about = "Portable, daemonless, content-addressable artifact store",
    styles = cli_styles(),
    help_template = ROOT_HELP_TEMPLATE
)]
struct Cli {
    /// Override the Loom store directory (defaults to LOOM_STORE or ~/.loom/store/v1)
    #[arg(long, env = "LOOM_STORE", global = true)]
    store: Option<PathBuf>,

    /// Emit versioned machine-readable JSON (`schema_version = 1`) on stdout
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Resolve `loom.toml`, validate declared `platforms`, and write `loom.lock`
    Lock {
        /// Path to `loom.toml` (defaults to `./loom.toml`)
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Resolve or update only this single artifact (preserving others in `loom.lock`)
        #[arg(long)]
        artifact: Option<String>,
        /// Re-fetch upstream sources even when `recipe_digest` is unchanged
        #[arg(long)]
        update: bool,
    },
    /// Pre-populate `~/.loom/store` from `loom.lock` without writing a working tree
    Fetch {
        /// Path to `loom.toml` (defaults to `./loom.toml`)
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Fetch only this single artifact
        #[arg(long)]
        artifact: Option<String>,
        /// Refuse to proceed if `loom.lock` is missing or differs from `loom.toml`
        #[arg(long)]
        frozen: bool,
    },
    /// Ingest a local directory into the chunk store
    Ingest {
        /// Source directory to ingest
        source: PathBuf,
        /// Pin the ingested snapshot under a durable Tier 1 name
        #[arg(long)]
        name: Option<String>,
        /// Optional human reason for this Tier 1 pin (requires `--name`)
        #[arg(long, requires = "name")]
        reason: Option<String>,
    },
    /// Materialize an artifact (or subtree `<ref>[:<subpath>]`) as ordinary independent files
    Checkout {
        /// Artifact reference (`<name>`, `pin:<name>`, `lock:<name>`, `snap_<ULID>`, `blake3:<hex>`, optionally `:<subpath>`)
        reference: String,
        /// Destination path (must not exist or must be an empty directory)
        target: PathBuf,
        /// Scope bare references to this `loom.toml` / `loom.lock`
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Forbid network access on cache miss
        #[arg(long)]
        offline: bool,
        /// Refuse to proceed if `loom.lock` is missing or differs from `loom.toml`
        #[arg(long)]
        frozen: bool,
        /// Hash cloned single-chunk files to verify content in userspace
        #[arg(long)]
        verify: bool,
    },
    /// Replace a local directory in place with independent copies backed by the chunk store
    Sync {
        /// Local quiescent directory to sync
        dir: PathBuf,
        /// Pin the synced snapshot under a durable Tier 1 name
        #[arg(long)]
        name: Option<String>,
        /// Optional human reason for this Tier 1 pin (requires `--name`)
        #[arg(long, requires = "name")]
        reason: Option<String>,
        /// Allow dropping non-portable host metadata (ACLs, xattrs, alternate streams, restricted modes); each drop is logged
        #[arg(long)]
        allow_lossy_metadata: bool,
    },
    /// Pin an existing snapshot, tree, or cached lockfile artifact in Tier 1 (never auto-evicted)
    Pin {
        /// Reference to pin (`snap_...`, pin name, `lock:<name>`, or tree digest)
        reference: String,
        /// Optional unique human-readable pin name
        #[arg(long)]
        name: Option<String>,
        /// Optional human reason explaining why this Tier 1 pin exists
        #[arg(long)]
        reason: Option<String>,
    },
    /// Remove a Tier 1 pin so unshared chunks become eligible for GC
    Unpin {
        /// Pin name or `snap_<ULID>`
        target: String,
        /// Preview which pin(s) and chunk bytes would be affected without modifying the store
        #[arg(long)]
        dry_run: bool,
    },
    /// Inspect workspace artifact cache state, pins, workspaces, and store usage
    #[command(alias = "cache")]
    Status {
        /// Show the global store view (all pins, workspaces, cache entries, and incidence matrix)
        #[arg(long)]
        all: bool,
        /// Path to `loom.toml` (defaults to nearest enclosing `loom.toml` / `loom.lock`)
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Walk `chunks/` on disk to observe physical blob totals alongside catalog totals
        #[arg(long, alias = "scan-blobs")]
        reconcile_disk: bool,
        /// Maximum number of columns in the `--all` shared chunk-set incidence matrix
        #[arg(long, default_value_t = DEFAULT_MAX_INCIDENCE_COLUMNS)]
        max_columns: usize,
        /// Do not truncate column labels in the `--all` incidence matrix
        #[arg(long)]
        no_truncate: bool,
    },
    /// Verify catalog objects, chunk blobs, and `.meta` exports against BLAKE3 digests
    Verify,
    /// Collect stale lockfile roots, over-budget Tier 3 caches, unreachable objects, and chunks
    Gc {
        /// Preview what would be removed without modifying the store
        #[arg(long)]
        dry_run: bool,
        /// Override evictable Tier 3 cache budget (e.g. `20GiB`, `500MiB`, `0`)
        #[arg(long)]
        cache_budget: Option<String>,
        /// Evict all Tier 3 snapshots down to 0 bytes (preserving Tier 1 pins & Tier 2 live lockfiles)
        #[arg(long)]
        prune_cache: bool,
        /// Hypothetically drop one or more roots (`pin:<name>`, `snap_<ULID>`, `loom.lock` path, or `cache`) during `--dry-run`
        #[arg(long = "what-if-drop", value_name = "ROOT", requires = "dry_run")]
        what_if_drop: Vec<String>,
        /// Launch the read-only interactive terminal "what-if" cleanup selector (never mutates files)
        #[arg(short = 'i', long = "interactive", conflicts_with_all = ["what_if_drop"])]
        interactive: bool,
    },
    /// Inspect or resume interrupted `loom sync` journals
    Recover {
        /// Preview journal states without modifying files, journals, or catalog
        #[arg(long, conflicts_with = "ack_manual")]
        dry_run: bool,
        /// Dismiss an ambiguous recovery journal after manual inspection
        #[arg(long, value_name = "OP_UUID", conflicts_with = "dry_run")]
        ack_manual: Option<String>,
    },
    /// Inspect identity, provenance, portability, and accounting of an artifact or subpath
    Inspect {
        /// Artifact reference (`<name>`, `pin:<name>`, `lock:<name>`, `snap_<ULID>`, `blake3:<hex>`, optionally `:<subpath>`)
        reference: String,
        /// Scope workspace resolution to this `loom.toml`
        #[arg(long)]
        manifest: Option<PathBuf>,
    },
    /// List entries inside a stored artifact directory or subpath without checking out
    Ls {
        /// Artifact reference (`<ref>[:<subpath>]`)
        reference: String,
        /// Recurse into subdirectories (up to RFC 0001 `MAX_TREE_DEPTH`)
        #[arg(short = 'R', long)]
        recursive: bool,
        /// Bound directory recursion to `<N>` levels (`>= 1`; implies recursive when `> 1`)
        #[arg(long)]
        max_depth: Option<usize>,
        /// Long format showing entry kind, executable flag (`x`/`-`), size, and digest/target
        #[arg(short = 'l', long)]
        long: bool,
        /// Scope workspace resolution to this `loom.toml`
        #[arg(long)]
        manifest: Option<PathBuf>,
    },
    /// Compare two artifact trees (stored refs and/or live local directories via `path:<dir>` or syntactic paths)
    Diff {
        /// Left operand (`<ref>[:<subpath>]`, `path:<dir>`, or syntactic path like `./dir`, `/abs/dir`)
        left: String,
        /// Right operand (`<ref>[:<subpath>]`, `path:<dir>`, or syntactic path like `./dir`, `/abs/dir`)
        right: String,
        /// Include per-file FastCDC chunk-reuse table (runs in-memory FastCDC for modified live files)
        #[arg(long)]
        chunks: bool,
        /// Show compact diff statistics and summary without expanding added/removed subtrees
        #[arg(long)]
        stat: bool,
        /// Scope workspace resolution to this `loom.toml`
        #[arg(long)]
        manifest: Option<PathBuf>,
    },
    /// Offline manifest validation and JSON Schema emission
    Config {
        #[command(subcommand)]
        action: ConfigCommand,
    },
    /// Catalog maintenance operations
    Catalog {
        #[command(subcommand)]
        action: CatalogCommand,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Validate `loom.toml` (and any sibling `loom.lock`) offline without opening the store
    Check {
        /// Path to `loom.toml` (defaults to nearest enclosing `loom.toml`)
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Fail with exit 2 if `loom.lock` is missing or drifted from `loom.toml`
        #[arg(long)]
        frozen: bool,
    },
    /// Emit canonical JSON Schema Draft 2020-12 for `loom.toml` or `loom.lock`
    Schema {
        /// Schema target (`manifest` for `loom.toml`, `lock` for `loom.lock`)
        #[arg(long, value_enum, default_value_t = CliSchemaTarget::Manifest)]
        target: CliSchemaTarget,
    },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum CliSchemaTarget {
    Manifest,
    Lock,
}

#[derive(Subcommand)]
enum CatalogCommand {
    /// Rebuild `catalog.sqlite` from `snapshots/*.meta` and live `journal/*.loom-journal`
    Rebuild,
}

fn emit_json<T: Serialize>(envelope: &JsonEnvelope<T>) {
    match serde_json::to_string(envelope) {
        Ok(line) => println!("{line}"),
        Err(e) => eprintln!("loom: failed to serialize JSON output: {e}"),
    }
}

fn command_name(cmd: &Command) -> &'static str {
    match cmd {
        Command::Lock { .. } => "lock",
        Command::Fetch { .. } => "fetch",
        Command::Ingest { .. } => "ingest",
        Command::Checkout { .. } => "checkout",
        Command::Sync { .. } => "sync",
        Command::Pin { .. } => "pin",
        Command::Unpin { .. } => "unpin",
        Command::Status { .. } => "status",
        Command::Inspect { .. } => "inspect",
        Command::Ls { .. } => "ls",
        Command::Diff { .. } => "diff",
        Command::Config { action } => match action {
            ConfigCommand::Check { .. } => "config check",
            ConfigCommand::Schema { .. } => "config schema",
        },
        Command::Verify => "verify",
        Command::Gc { .. } => "gc",
        Command::Recover { .. } => "recover",
        Command::Catalog { .. } => "catalog",
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json_mode = cli.json;
    let cmd_name = command_name(&cli.command);

    if !json_mode {
        install_default_warning_handler(Arc::new(|w| {
            eprintln!("{w}");
        }));
    }

    let paths = match StorePaths::resolve(cli.store) {
        Ok(p) => p,
        Err(err) => return finish_error(json_mode, cmd_name, Vec::new(), err),
    };

    if json_mode
        && !matches!(
            cli.command,
            Command::Status { .. }
                | Command::Inspect { .. }
                | Command::Ls { .. }
                | Command::Diff { .. }
                | Command::Config { .. }
                | Command::Verify
                | Command::Gc { .. }
                | Command::Recover { .. }
                | Command::Unpin { .. }
        )
    {
        let err = LoomError::JsonUnsupported {
            command: cmd_name.to_owned(),
        };
        return finish_error(true, cmd_name, Vec::new(), err);
    }

    match run_command(cli.command, &paths, json_mode) {
        Ok(code) => code,
        Err((warnings, err)) => finish_error(json_mode, cmd_name, warnings, err),
    }
}

fn finish_error(
    json_mode: bool,
    command: &str,
    warnings: Vec<loom::diag::LoomWarning>,
    err: LoomError,
) -> ExitCode {
    let code = err.exit_code();
    if json_mode {
        let env: JsonEnvelope<serde_json::Value> = JsonEnvelope::err(command, None, warnings, &err);
        emit_json(&env);
    } else {
        for w in &warnings {
            eprintln!("{w}");
        }
        let report = miette::Report::new(err);
        eprintln!("{report:?}");
    }
    ExitCode::from(code)
}

fn run_command(
    command: Command,
    paths: &StorePaths,
    json_mode: bool,
) -> std::result::Result<ExitCode, (Vec<loom::diag::LoomWarning>, LoomError)> {
    let map_err = |e: LoomError| (Vec::new(), e);

    match command {
        Command::Lock {
            manifest,
            artifact,
            update,
        } => {
            let r = lock_manifest(
                paths,
                LockOptions {
                    manifest_path: manifest,
                    artifact,
                    update,
                    ..Default::default()
                },
            )
            .map_err(map_err)?;
            println!("Wrote {} ({} ms):", r.lock_path.display(), r.elapsed_ms);
            for a in &r.artifacts {
                if a.preserved_from_existing_lock {
                    println!("  [kept]   {} -> {}", a.name, a.tree_digest);
                } else {
                    println!(
                        "  [locked] {} -> {} ({} logical | {} new, {} reused)",
                        a.name,
                        a.tree_digest,
                        format_bytes(a.logical_bytes),
                        format_bytes(a.new_chunk_bytes),
                        format_bytes(a.reused_chunk_bytes),
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Fetch {
            manifest,
            artifact,
            frozen,
        } => {
            let r = fetch_manifest(
                paths,
                FetchOptions {
                    manifest_path: manifest,
                    artifact,
                    frozen,
                    ..Default::default()
                },
            )
            .map_err(map_err)?;
            println!("Fetched from {} ({} ms):", r.lock_path.display(), r.elapsed_ms);
            for a in &r.artifacts {
                let tag = if a.cache_hit { "hit " } else { "miss" };
                println!(
                    "  [{tag}] {} -> {} ({}, {} new, {} reused)",
                    a.name,
                    a.tree_digest,
                    a.snapshot_id,
                    format_bytes(a.new_chunk_bytes),
                    format_bytes(a.reused_chunk_bytes),
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Ingest {
            source,
            name,
            reason,
        } => {
            let r = ingest_directory_with_reason(
                paths,
                &source,
                name.as_deref(),
                reason.as_deref(),
            )
            .map_err(map_err)?;
            println!("Snapshot: {}", r.snapshot_id);
            println!("Tree:     {}", r.root_tree_digest);
            if let Some(ref tag) = r.pin_name {
                println!("Pin:      {tag} (Tier 1 durable)");
            } else {
                println!(
                    "Hint:     unnamed snapshot (Tier 3 evictable). Pin permanently with `loom pin {} --name <tag>`.",
                    r.snapshot_id
                );
            }
            println!(
                "Ingested: {} files, {} dirs, {} symlinks | {} files ({} new, {} reused) in {} ms",
                r.files,
                r.directories,
                r.symlinks,
                format_bytes(r.logical_bytes),
                format_bytes(r.new_chunk_bytes),
                format_bytes(r.reused_chunk_bytes),
                r.elapsed_ms
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Checkout {
            reference,
            target,
            manifest,
            offline,
            frozen,
            verify,
        } => {
            let r = checkout(
                paths,
                &reference,
                &target,
                CheckoutOptions {
                    manifest_path: manifest,
                    offline,
                    frozen,
                    verify,
                    ..Default::default()
                },
            )
            .map_err(map_err)?;
            println!("Checked out: {} -> {}", r.root_tree_digest, target.display());
            println!(
                "Materialized: {} cloned ({}), {} copied ({}), {} assembled ({}), {} empty, {} symlinks in {} ms",
                r.cloned_files,
                format_bytes(r.cloned_bytes),
                r.copied_files,
                format_bytes(r.copied_bytes),
                r.assembled_files,
                format_bytes(r.assembled_bytes),
                r.empty_files,
                r.symlinks,
                r.elapsed_ms
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Sync {
            dir,
            name,
            reason,
            allow_lossy_metadata,
        } => {
            let r = sync_directory(
                paths,
                &dir,
                SyncOptions {
                    name,
                    reason,
                    allow_lossy_metadata,
                    ..Default::default()
                },
            )
            .map_err(map_err)?;
            println!("Snapshot: {}", r.snapshot_id);
            println!("Tree:     {}", r.root_tree_digest);
            if let Some(ref tag) = r.pin_name {
                println!("Pin:      {tag} (Tier 1 durable)");
            } else {
                println!(
                    "Hint:     unnamed sync snapshot (Tier 3 evictable). Pin permanently with `loom pin {} --name <tag>`.",
                    r.snapshot_id
                );
            }
            println!(
                "Synced ({}): {} files ({} new, {} reused) | {} cloned ({}), {} copied ({}), {} assembled ({}) in {} ms",
                describe_swap_strategy(r.swap_strategy),
                format_bytes(r.logical_bytes),
                format_bytes(r.new_chunk_bytes),
                format_bytes(r.reused_chunk_bytes),
                r.checkout.cloned_files,
                format_bytes(r.checkout.cloned_bytes),
                r.checkout.copied_files,
                format_bytes(r.checkout.copied_bytes),
                r.checkout.assembled_files,
                format_bytes(r.checkout.assembled_bytes),
                r.elapsed_ms
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Pin {
            reference,
            name,
            reason,
        } => {
            let (sid, pin_name) =
                pin_artifact_with_reason(paths, &reference, name.as_deref(), reason.as_deref())
                    .map_err(map_err)?;
            match pin_name {
                Some(n) => println!("Pinned {sid} as `{n}` (Tier 1 durable)."),
                None => println!("Pinned {sid} (Tier 1 durable)."),
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Unpin { target, dry_run } => {
            let warnings = WarningCollector::new();
            let outcome = inspect_unpin(paths, &target, dry_run, &warnings)
                .map_err(|e| (warnings.snapshot_sorted(), e))?;
            if json_mode {
                emit_json(&JsonEnvelope::ok("unpin", outcome));
            } else {
                for w in &outcome.warnings {
                    eprintln!("{w}");
                }
                let r = &outcome.data;
                if r.dry_run {
                    println!(
                        "Dry run: removing Tier 1 pin `{}` ({} pin(s){})",
                        r.target,
                        r.pins_affected,
                        r.snapshot_id
                            .as_deref()
                            .map(|s| format!(", {s}"))
                            .unwrap_or_default()
                    );
                    if let Some(ref reason) = r.reason {
                        println!("  Reason: \"{reason}\"");
                    }
                    println!(
                        "  Other active pins on this snapshot: {}",
                        if r.other_active_pins == 0 {
                            "none".to_owned()
                        } else {
                            r.other_active_pins.to_string()
                        }
                    );
                    if let Some(ref impact) = r.chunk_impact {
                        println!(
                            "\nChunk impact if unpinned (distinct stored chunks: {}):",
                            format_bytes(r.distinct_chunk_bytes)
                        );
                        println!(
                            "  Newly unreachable (eligible for `loom gc`): {:>10}",
                            format_bytes(impact.newly_unreachable_bytes)
                        );
                        println!(
                            "  Newly demoted to Tier 3 cache:              {:>10}",
                            format_bytes(impact.newly_demoted_to_cache_bytes)
                        );
                        println!(
                            "  Still protected by other roots:             {:>10} ({} root(s))",
                            format_bytes(impact.still_protected_bytes),
                            impact.blocking_protected_roots.len()
                        );
                    }
                    println!("\nNo pins or files were modified. Run without `--dry-run` followed by `loom gc` to remove chunks.");
                    println!("Note: Deleting chunk blobs does not guarantee immediate OS free space if CoW checkouts still hold those extents.");
                } else {
                    println!(
                        "Removed {} Tier 1 pin(s) for `{}`.",
                        r.pins_affected, r.target
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Status {
            all,
            manifest,
            reconcile_disk,
            max_columns,
            no_truncate,
        } => {
            let warnings = WarningCollector::new();
            let outcome = inspect_status(
                paths,
                &StatusOptions {
                    all,
                    manifest_path: manifest,
                    start_dir: None,
                    reconcile_disk,
                    max_columns,
                },
                &warnings,
            )
            .map_err(|e| (warnings.snapshot_sorted(), e))?;
            if json_mode {
                emit_json(&JsonEnvelope::ok("status", outcome));
            } else {
                for w in &outcome.warnings {
                    eprintln!("{w}");
                }
                print_status_human(&outcome.data, no_truncate);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Verify => {
            let warnings = WarningCollector::new();
            let outcome = inspect_verify(paths, &warnings)
                .map_err(|e| (warnings.snapshot_sorted(), e))?;
            if json_mode {
                emit_json(&JsonEnvelope::ok("verify", outcome));
            } else {
                for w in &outcome.warnings {
                    eprintln!("{w}");
                }
                let r = &outcome.data;
                println!(
                    "Store verified cleanly: {} objects, {} chunks, {} .meta exports.",
                    r.objects_checked, r.chunks_checked, r.meta_files_checked
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Gc {
            dry_run,
            cache_budget,
            prune_cache,
            what_if_drop,
            interactive,
        } => {
            if interactive {
                if json_mode {
                    return Err((
                        Vec::new(),
                        LoomError::SyncPrecondition {
                            path: paths.root.clone(),
                            reason: "`loom gc --interactive` cannot be combined with `--json`"
                                .to_owned(),
                            help: Some(
                                "Use `loom gc --dry-run --what-if-drop <root>... --json` instead."
                                    .to_owned(),
                            ),
                        },
                    ));
                }
                let warnings = WarningCollector::new();
                let analysis = RetentionAnalysis::load(
                    paths,
                    AnalysisOptions {
                        scan_unreferenced_blobs: false,
                    },
                    &warnings,
                )
                .map_err(|e| (warnings.snapshot_sorted(), e))?;
                for w in warnings.snapshot_sorted() {
                    eprintln!("{w}");
                }
                if let Some(summary) =
                    run_interactive_cleanup_preview(&analysis).map_err(map_err)?
                {
                    println!("{summary}");
                }
                return Ok(ExitCode::SUCCESS);
            }

            let budget_override = match cache_budget {
                Some(ref s) => Some(parse_byte_size(s).map_err(map_err)?),
                None => None,
            };
            let warnings = WarningCollector::new();
            let (outcome, blocking_err) = inspect_gc_with_what_if(
                paths,
                GcOptions {
                    dry_run,
                    cache_budget_override: budget_override,
                    prune_cache,
                    ..Default::default()
                },
                &what_if_drop,
                &warnings,
            )
            .map_err(|e| (warnings.snapshot_sorted(), e))?;
            if json_mode {
                if let Some(err) = blocking_err {
                    let code = err.exit_code();
                    let env = JsonEnvelope::err("gc", Some(outcome.data), outcome.warnings, &err);
                    emit_json(&env);
                    return Ok(ExitCode::from(code));
                }
                emit_json(&JsonEnvelope::ok("gc", outcome));
                return Ok(ExitCode::SUCCESS);
            } else {
                for w in &outcome.warnings {
                    eprintln!("{w}");
                }
                let r = &outcome.data;
                let prune_phrase = if r.dry_run {
                    format!(
                        "{} stale lockfile row(s) would be pruned",
                        r.stale_lockfile_rows_pruned
                    )
                } else {
                    format!(
                        "{} stale lockfile row(s) pruned",
                        r.stale_lockfile_rows_pruned
                    )
                };
                let evict_verb = if r.dry_run { "would evict" } else { "evicted" };
                let retain_verb = if r.dry_run { "would retain" } else { "retained" };
                let remove_verb = if r.dry_run { "Would remove" } else { "Removed" };
                println!(
                    "Protected: {} Tier 1 root(s), {} live lockfile(s) ({prune_phrase})",
                    r.tier1_roots, r.tier2_live_lockfiles
                );
                println!(
                    "Tier 3 cache: {} -> {} (budget {}); {evict_verb} {} Band A, {} Band B; {retain_verb} {}",
                    format_bytes(r.evictable_bytes_before),
                    format_bytes(r.evictable_bytes_after),
                    format_bytes(r.budget_bytes),
                    r.tier3_band_a_evicted,
                    r.tier3_band_b_evicted,
                    r.tier3_retained,
                );
                println!(
                    "{remove_verb}: {} snapshots, {} objects, {} chunks ({}), {} stale .meta files.",
                    r.snapshots_removed,
                    r.objects_removed,
                    r.chunks_removed,
                    format_bytes(r.bytes_freed),
                    r.stale_meta_removed,
                );
                if !r.blocked_by_unreadable_journals.is_empty() {
                    println!("\nAttention — Unreadable Sync Journals (real `loom gc` will refuse to delete chunks until resolved):");
                    for j in &r.blocked_by_unreadable_journals {
                        println!("  {} ({})", j.path, j.reason);
                    }
                }
                if let Some(ref preview) = r.what_if_preview {
                    println!(
                        "\nWhat-if union drop ({} root(s){}):",
                        preview.selected_roots.len(),
                        if preview.prune_cache {
                            " + prune cache"
                        } else {
                            ""
                        }
                    );
                    println!(
                        "  Newly unreachable (eligible for `loom gc`): {:>10} ({} chunks)",
                        format_bytes(preview.newly_unreachable_bytes),
                        preview.newly_unreachable_chunks
                    );
                    println!(
                        "  Newly demoted to Tier 3 cache:              {:>10}",
                        format_bytes(preview.newly_demoted_to_cache_bytes)
                    );
                    println!(
                        "  Still protected outside selection:          {:>10} ({} root(s))",
                        format_bytes(preview.still_protected_bytes),
                        preview.blocking_protected_roots.len()
                    );
                }
                if r.dry_run {
                    println!("Note: Deleting chunk blobs removes the store's copy; OS free space may lag if CoW checkouts still hold those extents.");
                }
                if let Some(err) = blocking_err {
                    return Err((Vec::new(), err));
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Recover {
            dry_run,
            ack_manual,
        } => {
            let warnings = WarningCollector::new();
            let (outcome, ambiguous_err) =
                inspect_recover(paths, dry_run, ack_manual.as_deref(), &warnings)
                    .map_err(|e| (warnings.snapshot_sorted(), e))?;
            if json_mode {
                if let Some(err) = ambiguous_err {
                    let code = err.exit_code();
                    let env =
                        JsonEnvelope::err("recover", Some(outcome.data), outcome.warnings, &err);
                    emit_json(&env);
                    return Ok(ExitCode::from(code));
                }
                emit_json(&JsonEnvelope::ok("recover", outcome));
                return Ok(ExitCode::SUCCESS);
            }

            for w in &outcome.warnings {
                eprintln!("{w}");
            }
            let r = &outcome.data;
            if let Some(ref op) = r.ack_manual {
                println!("Dismissed ambiguous recovery journal `{op}`.");
                return Ok(ExitCode::SUCCESS);
            }
            if r.journals.is_empty() {
                println!("No pending sync recovery journals.");
                return Ok(ExitCode::SUCCESS);
            }
            for j in &r.journals {
                match j.state {
                    "original_intact" => {
                        let t = j.target_path.as_deref().unwrap_or("<unknown>");
                        if r.dry_run {
                            println!(
                                "[State 1] {}: original intact at `{t}` (would clean stage and journal)",
                                j.op_uuid
                            );
                        } else {
                            println!(
                                "[State 1] {}: original intact at `{t}` (cleaned stage)",
                                j.op_uuid
                            );
                        }
                    }
                    "restore_backup" => {
                        let t = j.target_path.as_deref().unwrap_or("<unknown>");
                        if r.dry_run {
                            println!("[State 2] {}: would restore backup to `{t}`", j.op_uuid);
                        } else {
                            println!("[State 2] {}: restored backup to `{t}`", j.op_uuid);
                        }
                    }
                    "finalize_stage" => {
                        let t = j.target_path.as_deref().unwrap_or("<unknown>");
                        let sid = j.snapshot_id.as_deref().unwrap_or("<unknown>");
                        if r.dry_run {
                            println!(
                                "[State 3a] {}: would finalize `{t}` (snapshot {sid})",
                                j.op_uuid
                            );
                        } else {
                            println!(
                                "[State 3a] {}: finalized `{t}` (snapshot {sid})",
                                j.op_uuid
                            );
                        }
                    }
                    "resume_backup_cleanup" => {
                        let t = j.target_path.as_deref().unwrap_or("<unknown>");
                        if r.dry_run {
                            println!(
                                "[State 3b] {}: would finish backup cleanup for `{t}`",
                                j.op_uuid
                            );
                        } else {
                            println!(
                                "[State 3b] {}: completed backup cleanup for `{t}`",
                                j.op_uuid
                            );
                        }
                    }
                    "ambiguous" => {
                        if r.dry_run {
                            println!(
                                "[State 4] {}: ambiguous — would keep all directories untouched ({})",
                                j.op_uuid, j.summary
                            );
                        } else {
                            println!(
                                "[State 4] {}: ambiguous — kept all directories untouched ({})",
                                j.op_uuid, j.summary
                            );
                        }
                    }
                    other => println!("[{other}] {}: {}", j.op_uuid, j.summary),
                }
            }
            if let Some(err) = ambiguous_err {
                return Err((Vec::new(), err));
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Inspect {
            reference,
            manifest,
        } => {
            let collector = WarningCollector::new();
            let outcome = inspect_artifact(
                paths,
                &reference,
                &InspectOptions {
                    manifest_path: manifest,
                    start_dir: None,
                },
                &collector,
            )
            .map_err(|e| (collector.drain_sorted(), e))?;
            if json_mode {
                emit_json(&JsonEnvelope::ok("inspect", outcome));
            } else {
                for w in &outcome.warnings {
                    eprintln!("{w}");
                }
                print_inspect_human(&outcome.data);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Ls {
            reference,
            recursive,
            max_depth,
            long,
            manifest,
        } => {
            let collector = WarningCollector::new();
            let outcome = inspect_ls(
                paths,
                &reference,
                &LsOptions {
                    recursive,
                    max_depth,
                    manifest_path: manifest,
                    start_dir: None,
                },
                &collector,
            )
            .map_err(|e| (collector.drain_sorted(), e))?;
            if json_mode {
                emit_json(&JsonEnvelope::ok("ls", outcome));
            } else {
                for w in &outcome.warnings {
                    eprintln!("{w}");
                }
                print_ls_human(&outcome.data, long);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Diff {
            left,
            right,
            chunks,
            stat,
            manifest,
        } => {
            let collector = WarningCollector::new();
            let outcome = inspect_diff(
                paths,
                &left,
                &right,
                &DiffOptions {
                    chunks,
                    stat,
                    manifest_path: manifest,
                    start_dir: None,
                },
                &collector,
            )
            .map_err(|e| (collector.drain_sorted(), e))?;
            if json_mode {
                emit_json(&JsonEnvelope::ok("diff", outcome));
            } else {
                for w in &outcome.warnings {
                    eprintln!("{w}");
                }
                print_diff_human(&outcome.data, chunks, stat);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Config { action } => match action {
            ConfigCommand::Check { manifest, frozen } => {
                let collector = WarningCollector::new();
                let (outcome, terminal_err) = inspect_config_check(
                    &ConfigCheckOptions {
                        manifest_path: manifest,
                        start_dir: None,
                        frozen,
                    },
                    &collector,
                )
                .map_err(|e| (collector.drain_sorted(), e))?;
                if json_mode {
                    if let Some(err) = terminal_err {
                        let code = err.exit_code();
                        emit_json(&JsonEnvelope::err(
                            "config check",
                            Some(outcome.data),
                            outcome.warnings,
                            &err,
                        ));
                        return Ok(ExitCode::from(code));
                    }
                    emit_json(&JsonEnvelope::ok("config check", outcome));
                    Ok(ExitCode::SUCCESS)
                } else {
                    for w in &outcome.warnings {
                        eprintln!("{w}");
                    }
                    print_config_check_human(&outcome.data);
                    if let Some(err) = terminal_err {
                        let code = err.exit_code();
                        let report = miette::Report::new(err);
                        eprintln!("{report:?}");
                        return Ok(ExitCode::from(code));
                    }
                    Ok(ExitCode::SUCCESS)
                }
            }
            ConfigCommand::Schema { target } => {
                let t = match target {
                    CliSchemaTarget::Manifest => ConfigSchemaTarget::Manifest,
                    CliSchemaTarget::Lock => ConfigSchemaTarget::Lock,
                };
                let outcome = inspect_config_schema(t);
                if json_mode {
                    emit_json(&JsonEnvelope::ok("config schema", outcome));
                } else {
                    match serde_json::to_string_pretty(&outcome.data.json_schema) {
                        Ok(pretty) => println!("{pretty}"),
                        Err(e) => {
                            return Err((
                                Vec::new(),
                                LoomError::Wire(format!("failed to serialize JSON Schema: {e}")),
                            ));
                        }
                    }
                }
                Ok(ExitCode::SUCCESS)
            }
        },
        Command::Catalog { action } => match action {
            CatalogCommand::Rebuild => {
                let lock = paths.acquire_exclusive().map_err(map_err)?;
                let r = rebuild_catalog(paths, &lock).map_err(map_err)?;
                println!(
                    "Rebuilt catalog.sqlite: {} snapshots, {} objects, {} active pins, {} reserved sync pins.",
                    r.snapshots_restored,
                    r.objects_restored,
                    r.pins_restored,
                    r.reserved_pins_replayed
                );
                Ok(ExitCode::SUCCESS)
            }
        },
    }
}

fn print_status_human(report: &loom::inspect::StatusReport, no_truncate: bool) {
    let now = unix_now();
    match report.scope {
        StatusScope::Workspace => {
            if let Some(ws) = &report.workspace {
                println!("Workspace: {}", ws.root_dir);
                let manifest_desc = match (&ws.manifest_path, ws.manifest_status) {
                    (Some(p), ObservationStatus::Observed) => p.clone(),
                    (Some(p), ObservationStatus::Unreadable) => format!(
                        "{p} [unreadable: {}]",
                        ws.manifest_error.as_deref().unwrap_or("parse error")
                    ),
                    _ => "(none)".to_owned(),
                };
                let lock_desc = match (&ws.lockfile_path, ws.lockfile_status) {
                    (Some(p), ObservationStatus::Observed) => p.clone(),
                    (Some(p), ObservationStatus::Unreadable) => format!(
                        "{p} [unreadable: {}]",
                        ws.lockfile_error.as_deref().unwrap_or("parse error")
                    ),
                    _ => "(none)".to_owned(),
                };
                println!("  Manifest: {manifest_desc}");
                println!("  Lockfile: {lock_desc}");
                println!("Store: {} ({})", report.store.root, report.store.state);

                if ws.artifacts.is_empty() {
                    println!("\nArtifacts: (none)");
                } else {
                    println!("\nArtifacts ({}):", ws.artifacts.len());
                    for a in &ws.artifacts {
                        let drift_label = a.drift_state.human_label();
                        let size_info = match (a.logical_bytes, a.distinct_chunk_bytes) {
                            (Some(lb), Some(db)) => format!(
                                "  files: {:>10}  distinct: {:>10}  last recorded checkout: {}",
                                format_bytes(lb),
                                format_bytes(db),
                                a.usage.format_relative(now),
                            ),
                            _ => String::new(),
                        };
                        println!("  {:<20} {:<17}{size_info}", a.name, drift_label);
                    }
                }

                let part = &ws.storage.partition;
                if part.distinct_chunk_bytes > 0 || part.logical_bytes > 0 {
                    println!("\nWorkspace Storage (currently locked snapshots in local store):");
                    println!(
                        "  Files if checked out:            {:>10}",
                        format_bytes(part.logical_bytes)
                    );
                    println!(
                        "  Distinct stored chunks:          {:>10}",
                        format_bytes(part.distinct_chunk_bytes)
                    );
                    println!(
                        "    Shared with other protected:   {:>10}  ({} other protected root(s); run `loom status --all` to list)",
                        format_bytes(part.shared_with_protected_bytes),
                        ws.storage.other_protected_holder_count,
                    );
                    println!(
                        "    Shared only with cache:        {:>10}  (demotes to Tier 3 if workspace is dropped)",
                        format_bytes(part.shared_with_cache_only_bytes)
                    );
                    println!(
                        "    Only used here:                {:>10}  (immediately eligible for `loom gc` if dropped)",
                        format_bytes(part.exclusive_bytes)
                    );
                }
                println!("\nNote: Chunk bytes measure stored payloads, not OS blocks; CoW checkouts may still hold extents after `loom gc`.");
                println!("Run `loom status --all` to inspect all pins, workspaces, and the shared chunk-set matrix.");
            }
        }
        StatusScope::StoreSummary => {
            println!("Loom Store: {}", report.store.root);
            if report.store.state == "absent" {
                println!(
                    "Store has not been initialized yet (no files were created). Cache budget: {}.",
                    format_bytes(report.store.cache_budget_bytes)
                );
                return;
            }
            if let Some(s) = &report.summary {
                let cat_bytes = s.catalog_chunk_bytes.value.unwrap_or(0);
                let disk_note = match (s.disk_chunk_bytes.status, s.disk_chunk_bytes.value) {
                    (ObservationStatus::Observed, Some(b)) => {
                        format!(" | On disk: {}", format_bytes(b))
                    }
                    _ => " (catalog index; disk not scanned)".to_owned(),
                };
                println!(
                    "Catalog-indexed chunks: {} chunks ({}){disk_note}",
                    s.catalog_chunk_count,
                    format_bytes(cat_bytes),
                );
                println!(
                    "  Pins: {} ({}) | Workspaces (excl. pins): {} ({}) | Cache (excl. Tier 1-2): {} ({} snapshots) / {} budget",
                    format_bytes(s.tier1_protected_bytes),
                    s.pin_count,
                    format_bytes(s.tier2_protected_bytes),
                    s.workspace_count,
                    format_bytes(s.tier3_evictable_bytes),
                    s.tier3_snapshot_count,
                    format_bytes(report.store.cache_budget_bytes),
                );
                if s.unreadable_journal_count > 0 {
                    println!(
                        "  Attention: {} unreadable sync journal(s); run `loom status --all` for details.",
                        s.unreadable_journal_count
                    );
                }
                println!("Note: Chunk bytes measure stored payloads, not OS blocks; CoW checkouts may still hold extents after `loom gc`.");
                println!(
                    "No `loom.toml` or `loom.lock` found here. Run `loom status --all` to list all pins and workspaces."
                );
            }
        }
        StatusScope::Global => {
            println!("Loom Store: {}", report.store.root);
            if report.store.state == "absent" {
                println!(
                    "Store has not been initialized yet (no files were created). Cache budget: {}.",
                    format_bytes(report.store.cache_budget_bytes)
                );
                return;
            }
            if let Some(g) = &report.global {
                let cat_bytes = g.storage.catalog_chunk_bytes.value.unwrap_or(0);
                let disk_note = match (
                    g.storage.disk_chunk_bytes.status,
                    g.storage.disk_chunk_bytes.value,
                ) {
                    (ObservationStatus::Observed, Some(b)) => {
                        let orphan_note = match (
                            g.storage.unreferenced_blob_count,
                            g.storage.unreferenced_blob_bytes,
                        ) {
                            (Some(cnt), Some(ob)) if cnt > 0 => {
                                format!(", {cnt} unreferenced on disk ({})", format_bytes(ob))
                            }
                            _ => String::new(),
                        };
                        format!(" | On disk: {}{orphan_note}", format_bytes(b))
                    }
                    _ => " (catalog index; disk not scanned)".to_owned(),
                };
                println!(
                    "Catalog-indexed chunks: {} chunks ({}){disk_note}",
                    g.storage.catalog_chunk_count,
                    format_bytes(cat_bytes),
                );
                println!(
                    "  Tier 1 (explicit pins & journals):          {:>10}",
                    format_bytes(g.storage.tier1_protected_bytes)
                );
                println!(
                    "  Tier 2 (live workspaces, excl. Tier 1):     {:>10}",
                    format_bytes(g.storage.tier2_protected_bytes)
                );
                println!(
                    "  Tier 3 (evictable cache, excl. Tier 1-2):   {:>10}  (budget: {})",
                    format_bytes(g.storage.tier3_evictable_bytes),
                    format_bytes(report.store.cache_budget_bytes)
                );

                let unreadable_journals: Vec<_> = g
                    .journals
                    .iter()
                    .filter(|j| j.observation.status == ObservationStatus::Unreadable)
                    .collect();
                let unreadable_ws: Vec<_> = g
                    .workspaces
                    .iter()
                    .filter(|w| w.retention == "retained_conservatively")
                    .collect();
                if !unreadable_journals.is_empty() || !unreadable_ws.is_empty() {
                    println!("\nAttention:");
                    for j in unreadable_journals {
                        println!(
                            "  [unreadable journal]  {} ({}) — cleanup is blocked until resolved",
                            j.path,
                            j.observation.reason.as_deref().unwrap_or("unreadable")
                        );
                    }
                    for w in unreadable_ws {
                        println!(
                            "  [unreadable lockfile] {} ({}) — retained safely in Tier 2",
                            w.lockfile_path,
                            w.observation.reason.as_deref().unwrap_or("unreadable")
                        );
                    }
                }

                println!("\nTier 1 — Explicit Pins (never auto-evicted):");
                if g.pins.is_empty() {
                    println!("  (none)");
                } else {
                    for p in &g.pins {
                        let label = p.name.as_deref().unwrap_or("<unnamed>");
                        let age = if p.pinned_at > 0 {
                            format!("  pinned: {}", format_age_secs(now.saturating_sub(p.pinned_at)))
                        } else {
                            String::new()
                        };
                        println!(
                            "  {label:<20} {} [{}]  distinct: {:>10}  only here: {:>10}{age}  last recorded checkout: {}",
                            p.snapshot_id,
                            p.state,
                            format_bytes(p.partition.distinct_chunk_bytes),
                            format_bytes(p.partition.exclusive_bytes),
                            p.usage.format_relative(now),
                        );
                        if let Some(ref reason) = p.reason {
                            println!("    reason: \"{reason}\"");
                        }
                    }
                }

                println!("\nTier 2 — Project Workspaces (loom.lock roots):");
                if g.workspaces.is_empty() {
                    println!("  (none)");
                } else {
                    for w in &g.workspaces {
                        let status = match w.retention {
                            "live" => "live      ",
                            "retained_conservatively" => "unreadable",
                            "stale" => "stale     ",
                            other => other,
                        };
                        let stale_note = if w.retention != "stale" && w.stale_artifact_count > 0 {
                            format!(", {} stale", w.stale_artifact_count)
                        } else {
                            String::new()
                        };
                        println!(
                            "  [{status}] {} ({} locked{stale_note})  distinct: {:>10}  shared prot: {:>10}  cache-only: {:>10}  only here: {:>10}  last recorded checkout: {}",
                            w.lockfile_path,
                            w.artifact_count,
                            format_bytes(w.partition.distinct_chunk_bytes),
                            format_bytes(w.partition.shared_with_protected_bytes),
                            format_bytes(w.partition.shared_with_cache_only_bytes),
                            format_bytes(w.partition.exclusive_bytes),
                            w.usage.format_relative(now),
                        );
                        if let Some(reason) = &w.observation.reason {
                            println!(
                                "               kept safely until Loom can read it ({reason})"
                            );
                        }
                    }
                }

                println!("\nTier 3 — Budget-Evictable Cache:");
                if g.cache.is_empty() {
                    println!("  (none)");
                } else {
                    for c in &g.cache {
                        let band = if c.band == "band_a" { "Band A" } else { "Band B" };
                        println!(
                            "  [{band}] {} ({})  distinct: {:>10}  only here: {:>10}  last recorded checkout: {}",
                            c.snapshot_id,
                            c.origin,
                            format_bytes(c.partition.distinct_chunk_bytes),
                            format_bytes(c.partition.exclusive_bytes),
                            c.usage.format_relative(now),
                        );
                    }
                }

                if !g.incidence_matrix.rows.is_empty() {
                    print_incidence_matrix(&g.incidence_matrix, no_truncate);
                }

                println!("\nNote: Chunk bytes measure stored payloads, not OS blocks; CoW checkouts may still hold extents after `loom gc`.");
                println!("Tip: Preview removing roots without modifying anything:");
                println!("  `loom unpin <pin> --dry-run`");
                println!("  `loom gc --dry-run --what-if-drop <root>...`");
                println!("  `loom gc --interactive`");
            }
        }
    }
}

fn print_incidence_matrix(matrix: &loom::accounting::IncidenceMatrix, no_truncate: bool) {
    println!("\nShared Chunk Sets (disjoint — every chunk appears in exactly one row):");
    let labels: Vec<String> = matrix
        .columns
        .iter()
        .map(|c| {
            if !no_truncate && c.label.chars().count() > 16 {
                let prefix: String = c.label.chars().take(15).collect();
                format!("{prefix}…")
            } else {
                c.label.clone()
            }
        })
        .collect();
    let widths: Vec<usize> = labels.iter().map(|l| l.chars().count().max(6)).collect();

    let mut header = String::from("  ");
    for (lbl, &w) in labels.iter().zip(&widths) {
        header.push_str(&format!("{lbl:<width$}  ", width = w));
    }
    header.push_str("  CHUNK PAYLOAD");
    println!("{header}");

    let sep_len = header.chars().count().saturating_sub(2);
    for row in &matrix.rows {
        let mut line = String::from("  ");
        for (&present, &w) in row.holders.iter().zip(&widths) {
            let dot = if present { "●" } else { "·" };
            line.push_str(&format!("{dot:<width$}  ", width = w));
        }
        line.push_str(&format!("{:>15}", format_bytes(row.chunk_bytes)));
        println!("{line}");
    }
    println!("  {}", "-".repeat(sep_len));
    let total_label = "Total catalog-indexed stored chunks";
    let pad = sep_len.saturating_sub(total_label.len() + 15);
    println!(
        "  {total_label}{}{:>15}",
        " ".repeat(pad),
        format_bytes(matrix.total_chunk_bytes)
    );
}

fn short_digest(d: &str) -> String {
    if d.len() > 22 {
        format!("{}...{}", &d[..15], &d[d.len() - 4..])
    } else {
        d.to_owned()
    }
}

fn format_signed_bytes(delta: i128) -> String {
    if delta == 0 {
        "0 B".to_owned()
    } else if delta > 0 {
        format!("+{}", format_bytes(delta as u64))
    } else {
        format!("-{}", format_bytes(delta.unsigned_abs() as u64))
    }
}

fn print_inspect_human(r: &ArtifactInspectReport) {
    let now = unix_now();
    let ws_suffix = r
        .workspace
        .as_ref()
        .map(|w| format!(" (workspace: {})", w.root_dir))
        .unwrap_or_default();
    println!("Reference:          {}{ws_suffix}", r.identity.input);
    if let Some(ref sp) = r.subpath {
        println!("Subpath:            {sp} ({})", r.target_kind);
    }
    println!("Tree digest:        {}", r.identity.tree_digest);
    if let Some(ref sub_td) = r.subtree_digest {
        println!("Subtree digest:     {sub_td}");
    }

    if r.cached.value == Some(true) {
        let snap_info = match (&r.identity.snapshot_id, &r.identity.origin) {
            (Some(sid), Some(orig)) => format!(" (snapshot {sid}, origin: {orig})"),
            (Some(sid), None) => format!(" (snapshot {sid})"),
            _ => " (catalog tree object)".to_owned(),
        };
        println!("Cached locally:     yes{snap_info}");
    } else {
        let hint = r
            .workspace
            .as_ref()
            .map(|w| format!(" (run `loom fetch --artifact {}` to populate)", w.artifact_name))
            .unwrap_or_default();
        println!("Cached locally:     no{hint}");
    }

    if let Some(ref ws) = r.workspace {
        println!("Workspace drift:    {}", ws.drift_state.human_label());
    }

    if !r.pins.is_empty() {
        let formatted: Vec<String> = r
            .pins
            .iter()
            .map(|p| {
                let name = p.name.as_deref().unwrap_or("<unnamed>");
                let age = format_age_secs(now.saturating_sub(p.pinned_at));
                match &p.reason {
                    Some(reason) => format!("{name} (\"{reason}\", pinned {age} ago)"),
                    None => format!("{name} (pinned {age} ago)"),
                }
            })
            .collect();
        println!("Tier 1 pins:        {}", formatted.join(", "));
    }
    if r.cached.value == Some(true) {
        println!(
            "Last checkout:      {} (advisory)",
            r.usage.format_relative(now)
        );
    }

    if let Some(ref ws) = r.workspace {
        println!("\nRecipe & Source (from loom.lock):");
        println!("  Recipe digest:    {}", ws.recipe_digest);
        match &ws.source {
            LockedSource::Https { url, size, .. } => {
                println!("  Source:           {url} ({})", format_bytes(*size));
            }
            LockedSource::Path { path, size, .. } => {
                println!("  Source:           path:{path} ({})", format_bytes(*size));
            }
        }
        let steps: Vec<String> = ws
            .pipeline
            .steps
            .iter()
            .map(|s| match s.op.as_str() {
                "raw" => format!(
                    "raw(\"{}\"{})",
                    s.filename.as_deref().unwrap_or(""),
                    if s.executable == Some(true) { ", exec" } else { "" }
                ),
                "strip_prefix" => format!("strip_prefix(\"{}\")", s.prefix.as_deref().unwrap_or("")),
                "subpath" => format!("subpath(\"{}\")", s.path.as_deref().unwrap_or("")),
                other => other.to_owned(),
            })
            .collect();
        println!("  Pipeline:         {}", steps.join(" -> "));
        let plats: Vec<&str> = ws.platforms.iter().map(|p| p.as_str()).collect();
        println!("  Platforms:        {}", plats.join(", "));
    }

    if let Some(ref p) = r.portability.value {
        println!(
            "  Portability:      windows_invalid_names={}, case_collisions={}, unicode_normalization_collisions={}, has_symlinks={}",
            p.windows_invalid_names,
            p.case_collisions,
            p.unicode_normalization_collisions,
            p.has_symlinks
        );
    }

    if let Some(ref f) = r.file {
        println!("\nFile Details (observed from catalog):");
        println!("  Name:             {}", f.name);
        println!("  Executable:       {}", if f.executable { "x" } else { "-" });
        println!("  Size:             {}", format_bytes(f.size));
        println!("  File digest:      {}", f.file_digest);
        if let Some(ref md) = f.map_digest {
            println!(
                "  ChunkMap:         {} ({} chunks, {} distinct, profile {})",
                md,
                f.chunk_count,
                format_bytes(f.distinct_chunk_bytes),
                f.profile_id.unwrap_or(0)
            );
        } else {
            println!("  ChunkMap:         (empty file; 0 chunks)");
        }
    } else if let Some(ref s) = r.symlink {
        println!("\nSymlink Details (observed from catalog):");
        println!("  Name:             {}", s.name);
        println!("  Target:           -> {}", s.target);
        println!("  Resolves in tree: {}", s.resolved_in_tree);
    } else if let (Some(counts), Some(lbytes), Some(dbytes)) = (
        &r.counts.value,
        r.logical_bytes.value,
        r.distinct_chunk_bytes.value,
    ) {
        let prof_note = if r.chunk_profiles.is_empty() {
            String::new()
        } else {
            let ps: Vec<String> = r.chunk_profiles.iter().map(|p| p.to_string()).collect();
            format!(" (chunk profile {})", ps.join(", "))
        };
        println!("\nTree Accounting (observed from catalog):");
        println!(
            "  Entries:          {} files ({} executable, {} empty), {} dirs, {} symlinks",
            counts.files,
            counts.executable_files,
            counts.empty_files,
            counts.directories,
            counts.symlinks
        );
        println!("  Files if checked out:   {}", format_bytes(lbytes));
        println!(
            "  Distinct stored chunks: {}{prof_note}",
            format_bytes(dbytes)
        );
    } else {
        println!(
            "\nTree Accounting:    skipped ({})",
            r.counts
                .reason
                .as_deref()
                .unwrap_or("artifact tree is not cached in local store")
        );
    }
}

fn print_ls_human(r: &LsReport, long: bool) {
    for e in &r.entries {
        if !long {
            match e.kind {
                "dir" => println!("{}/", e.path),
                "symlink" => println!("{} -> {}", e.path, e.target.as_deref().unwrap_or("")),
                _ => println!("{}", e.path),
            }
        } else {
            match e.kind {
                "dir" => {
                    let td = short_digest(e.tree_digest.as_deref().unwrap_or(""));
                    println!("{:<7} - {:>12}  {:<22}  {}/", "dir", "-", td, e.path);
                }
                "file" => {
                    let ex = if e.executable == Some(true) { "x" } else { "-" };
                    let sz = format_bytes(e.size.unwrap_or(0));
                    let fd = short_digest(e.file_digest.as_deref().unwrap_or(""));
                    println!("{:<7} {ex} {:>12}  {:<22}  {}", "file", sz, fd, e.path);
                }
                "symlink" => {
                    let target = format!("-> {}", e.target.as_deref().unwrap_or(""));
                    println!("{:<7} - {:>12}  {:<22}  {}", "symlink", "-", target, e.path);
                }
                other => println!("{other:<7} - {:>12}  {}", "-", e.path),
            }
        }
    }
}

fn print_diff_human(r: &DiffReport, show_chunks: bool, stat: bool) {
    println!("Comparing {} -> {}", r.left.input, r.right.input);
    let left_dig = r
        .left
        .tree_digest
        .value
        .as_deref()
        .map(short_digest)
        .unwrap_or_else(|| format!("<{:?}>", r.left.tree_digest.status).to_lowercase());
    let right_dig = r
        .right
        .tree_digest
        .value
        .as_deref()
        .map(short_digest)
        .unwrap_or_else(|| format!("<{:?}>", r.right.tree_digest.status).to_lowercase());
    let left_meta = r
        .left
        .snapshot_id
        .as_deref()
        .or(r.left.path.as_deref())
        .map(|s| format!(" ({s})"))
        .unwrap_or_default();
    let right_meta = r
        .right
        .snapshot_id
        .as_deref()
        .or(r.right.path.as_deref())
        .map(|s| format!(" ({s})"))
        .unwrap_or_default();
    println!("  Left:   {left_dig}{left_meta}");
    println!("  Right:  {right_dig}{right_meta}");
    if r.folded_subtrees > 0 {
        println!(
            "  Merkle folding: skipped {} unchanged subtree(s)",
            r.folded_subtrees
        );
    }

    if r.identical {
        println!("\nTrees are identical.");
    } else if r.content_identical {
        println!(
            "\nContent is identical ({} file(s) with unobservable executable bits on host filesystem).",
            r.summary.executable_unobservable
        );
    }

    if !r.changes.is_empty() && !stat {
        println!("\nChanges:");
        for c in &r.changes {
            match c.kind {
                DiffChangeKind::Added => {
                    let detail = match c.right_kind {
                        Some("dir") => "(empty dir)".to_owned(),
                        Some("symlink") => format!("symlink -> {}", c.right_target.as_deref().unwrap_or("")),
                        _ => format!("+{}", format_bytes(c.right_size.unwrap_or(0))),
                    };
                    println!("  A  {:<36} {detail}", c.path);
                }
                DiffChangeKind::Removed => {
                    let detail = match c.left_kind {
                        Some("dir") => "(empty dir)".to_owned(),
                        Some("symlink") => format!("symlink -> {}", c.left_target.as_deref().unwrap_or("")),
                        _ => format!("-{}", format_bytes(c.left_size.unwrap_or(0))),
                    };
                    println!("  D  {:<36} {detail}", c.path);
                }
                DiffChangeKind::ModifiedContent => {
                    let delta =
                        c.right_size.unwrap_or(0) as i128 - c.left_size.unwrap_or(0) as i128;
                    let chunk_note = c.chunk_delta.as_ref().map(|cd| {
                        let total = cd.new_chunk_bytes + cd.reused_chunk_bytes;
                        let pct = if total > 0 {
                            (cd.reused_chunk_bytes as f64 / total as f64) * 100.0
                        } else {
                            0.0
                        };
                        format!(
                            "  (new chunks: {} / {}, {:.1}% reused)",
                            format_bytes(cd.new_chunk_bytes),
                            format_bytes(total),
                            pct
                        )
                    }).unwrap_or_default();
                    println!(
                        "  M  {:<36} {}{chunk_note}",
                        c.path,
                        format_signed_bytes(delta)
                    );
                }
                DiffChangeKind::ModifiedExecutable => {
                    let l = if c.left_executable == Some(true) { "x" } else { "-" };
                    let r = if c.right_executable == Some(true) { "x" } else { "-" };
                    println!("  X  {:<36} mode: {l} -> {r} (content unchanged)", c.path);
                }
                DiffChangeKind::ModifiedSymlink => {
                    println!(
                        "  L  {:<36} symlink: {} -> {}",
                        c.path,
                        c.left_target.as_deref().unwrap_or(""),
                        c.right_target.as_deref().unwrap_or("")
                    );
                }
                DiffChangeKind::TypeChanged => {
                    println!(
                        "  T  {:<36} {} -> {}",
                        c.path,
                        c.left_kind.unwrap_or("?"),
                        c.right_kind.unwrap_or("?")
                    );
                }
                DiffChangeKind::ExecutableUnobservable => {
                    println!(
                        "  ?  {:<36} executable bit unobservable on host filesystem (content unchanged)",
                        c.path
                    );
                }
                DiffChangeKind::NonCanonical => {
                    println!(
                        "  !  {:<36} non-canonical ({}, side={}): {}",
                        c.path,
                        c.non_canonical_reason
                            .map(|r| format!("{r:?}"))
                            .unwrap_or_else(|| "unknown".to_owned()),
                        c.side.unwrap_or("?"),
                        c.detail.as_deref().unwrap_or("")
                    );
                }
            }
            if show_chunks && let Some(ref cd) = c.chunk_delta {
                for ch in &cd.chunks {
                    let tag = match ch.reuse {
                        ChunkReuseStatus::ReusedSameFile => "reused(same)",
                        ChunkReuseStatus::ReusedOtherFile => "reused(other)",
                        ChunkReuseStatus::New => "new",
                    };
                    println!(
                        "       @{:>10}  {:>10}  {}  [{tag}]",
                        ch.offset,
                        format_bytes(u64::from(ch.length)),
                        short_digest(&ch.chunk_digest)
                    );
                }
            }
        }
    }

    println!("\nSummary:");
    println!(
        "  Changes: {} added, {} removed, {} modified (content), {} modified (executable), {} symlink, {} type changed, {} exec unobservable, {} non-canonical",
        r.summary.added,
        r.summary.removed,
        r.summary.modified_content,
        r.summary.modified_executable,
        r.summary.modified_symlink,
        r.summary.type_changed,
        r.summary.executable_unobservable,
        r.summary.non_canonical,
    );
    println!(
        "  Logical: {} net ({} added, {} removed, {} -> {} modified)",
        format_signed_bytes(r.summary.net_logical_bytes_delta),
        format_bytes(r.summary.added_logical_bytes),
        format_bytes(r.summary.removed_logical_bytes),
        format_bytes(r.summary.modified_left_logical_bytes),
        format_bytes(r.summary.modified_right_logical_bytes),
    );
    match &r.summary.chunks.value {
        Some(cs) => {
            let source_note = match r.summary.chunks.source {
                Some(loom::inspect::ObservationSource::CatalogIndex) => {
                    "catalog index, zero blob reads"
                }
                _ => "in-memory FastCDC",
            };
            println!(
                "  Chunks:  {} new ({} chunks), {} reused ({} chunks), {} removed ({} chunks) [{source_note}]",
                format_bytes(cs.new_chunk_bytes),
                cs.new_chunks,
                format_bytes(cs.reused_chunk_bytes),
                cs.reused_chunks,
                format_bytes(cs.removed_chunk_bytes),
                cs.removed_chunks,
            );
        }
        None => {
            println!(
                "  Chunks:  skipped ({})",
                r.summary
                    .chunks
                    .reason
                    .as_deref()
                    .unwrap_or("not computed")
            );
        }
    }
}

fn print_config_check_human(r: &ConfigCheckReport) {
    let manifest_status = if r.manifest_valid { "ok" } else { "invalid" };
    let schema_str = r
        .manifest_schema_version
        .map(|v| format!("schema = {v}, "))
        .unwrap_or_default();
    println!(
        "Manifest:  {} ({schema_str}{} artifact(s): {manifest_status})",
        r.manifest_path,
        r.artifacts.len()
    );
    if r.lockfile.present {
        let lock_status = if r.lockfile.valid {
            format!(
                "{} synced, {} drifted, {} unlocked, {} stale",
                r.lockfile.drift_summary.synced,
                r.lockfile.drift_summary.drifted,
                r.lockfile.drift_summary.unlocked,
                r.lockfile.drift_summary.stale_in_lockfile,
            )
        } else {
            "invalid".to_owned()
        };
        let lschema = r
            .lockfile
            .schema_version
            .map(|v| format!("schema = {v}: "))
            .unwrap_or_default();
        println!("Lockfile:  {} ({lschema}{lock_status})", r.lockfile.path);
    } else {
        println!("Lockfile:  {} (absent)", r.lockfile.path);
    }

    for a in &r.artifacts {
        let local_note = match (&a.local_source_path, &a.local_source_present) {
            (Some(p), Some(obs)) if obs.value == Some(true) => format!(" [local source `{p}` ok]"),
            (Some(p), Some(obs)) if obs.value == Some(false) => {
                format!(" [local source `{p}` missing]")
            }
            (Some(p), Some(obs)) => format!(
                " [local source `{p}` unreadable: {}]",
                obs.reason.as_deref().unwrap_or("error")
            ),
            _ => String::new(),
        };
        println!(
            "  {:<20} {}{local_note}",
            a.name,
            a.lock_state.human_label()
        );
    }

    if !r.diagnostics.is_empty() {
        println!("\nDiagnostics ({}):", r.diagnostics.len());
        for d in &r.diagnostics {
            println!("  [{}] {}: {}", d.code, d.field, d.message);
            if let Some(ref help) = d.help {
                println!("      help: {help}");
            }
        }
    }
}

