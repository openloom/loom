use std::path::PathBuf;
use std::sync::Arc;

use anstyle::{AnsiColor, Style};
use clap::{Parser, Subcommand, builder::Styles};
use miette::Result;

use loom::catalog::{StorePaths, rebuild_catalog};
use loom::diag::install_default_warning_handler;
use loom::journal::SwapStrategy;
use loom::ops::{
    CheckoutOptions, checkout, ingest_directory, pin_artifact, unpin_artifact, verify_store,
};
use loom::recipe::{format_bytes, parse_byte_size};
use loom::retention::{
    FetchOptions, GcOptions, LockOptions, WorkspaceLockState, fetch_manifest, gc_three_tier,
    lock_manifest, store_status,
};
use loom::sync::{
    RecoveryAction, SyncOptions, ack_manual_recovery, recover_command, sync_directory,
};

const ROOT_HELP_TEMPLATE: &str = "\
{about-with-newline}
{usage-heading} {usage}

Everyday:
  checkout      Materialize an artifact (or subtree) as ordinary independent files
  status        Inspect pins, project workspaces, and store disk usage (alias: cache)
  fetch         Pre-populate the local store from `loom.lock` without checking out
  lock          Resolve `loom.toml`, check declared `platforms`, and write `loom.lock`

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
    },
    /// Remove a Tier 1 pin so unshared chunks become eligible for GC
    Unpin {
        /// Pin name or `snap_<ULID>`
        target: String,
    },
    /// Inspect Tier 1 pins, Tier 2 live `loom.lock` workspaces, and Tier 3 cache disk costs
    #[command(alias = "cache")]
    Status,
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
    /// Catalog maintenance operations
    Catalog {
        #[command(subcommand)]
        action: CatalogCommand,
    },
}

#[derive(Subcommand)]
enum CatalogCommand {
    /// Rebuild `catalog.sqlite` from `snapshots/*.meta` and live `journal/*.loom-journal`
    Rebuild,
}

fn main() -> Result<()> {
    install_default_warning_handler(Arc::new(|w| {
        eprintln!("{w}");
    }));

    let cli = Cli::parse();
    let paths = StorePaths::resolve(cli.store)?;

    match cli.command {
        Command::Lock {
            manifest,
            artifact,
            update,
        } => {
            let r = lock_manifest(
                &paths,
                LockOptions {
                    manifest_path: manifest,
                    artifact,
                    update,
                    ..Default::default()
                },
            )?;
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
        }
        Command::Fetch {
            manifest,
            artifact,
            frozen,
        } => {
            let r = fetch_manifest(
                &paths,
                FetchOptions {
                    manifest_path: manifest,
                    artifact,
                    frozen,
                    ..Default::default()
                },
            )?;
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
        }
        Command::Ingest { source, name } => {
            let r = ingest_directory(&paths, &source, name.as_deref())?;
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
                &paths,
                &reference,
                &target,
                CheckoutOptions {
                    manifest_path: manifest,
                    offline,
                    frozen,
                    verify,
                    ..Default::default()
                },
            )?;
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
        }
        Command::Sync {
            dir,
            name,
            allow_lossy_metadata,
        } => {
            let r = sync_directory(
                &paths,
                &dir,
                SyncOptions {
                    name,
                    allow_lossy_metadata,
                    ..Default::default()
                },
            )?;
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
        }
        Command::Pin { reference, name } => {
            let (sid, pin_name) = pin_artifact(&paths, &reference, name.as_deref())?;
            match pin_name {
                Some(n) => println!("Pinned {sid} as `{n}` (Tier 1 durable)."),
                None => println!("Pinned {sid} (Tier 1 durable)."),
            }
        }
        Command::Unpin { target } => {
            let count = unpin_artifact(&paths, &target)?;
            println!("Removed {count} Tier 1 pin(s) for `{target}`.");
        }
        Command::Status => {
            let s = store_status(&paths)?;
            println!("Loom Store: {}", s.store_root.display());
            if !s.store_initialized {
                println!(
                    "Store has not been initialized yet (no files were created). Cache budget: {}.",
                    format_bytes(s.cache_budget_bytes)
                );
                return Ok(());
            }
            println!(
                "Stored chunk data: {} chunks ({}) | Pins: {} | Workspaces: {} | Cache: {} / {} budget",
                s.total_chunk_count,
                format_bytes(s.total_physical_chunk_bytes),
                format_bytes(s.tier1_protected_bytes),
                format_bytes(s.tier2_protected_bytes),
                format_bytes(s.tier3_evictable_bytes),
                format_bytes(s.cache_budget_bytes),
            );
            if !s.unreadable_journals.is_empty() {
                println!("\nAttention — Unreadable Sync Journals (cleanup is blocked until resolved):");
                for j in &s.unreadable_journals {
                    println!("  {} ({})", j.path.display(), j.reason);
                }
            }
            println!("\nTier 1 — Explicit Pins (never auto-evicted):");
            if s.tier1_pins.is_empty() {
                println!("  (none)");
            } else {
                for p in &s.tier1_pins {
                    let label = p.name.as_deref().unwrap_or("<unnamed>");
                    println!(
                        "  {label:<24} {} [{}]  files: {:>10}  only here: {:>10}",
                        p.snapshot_id,
                        p.state,
                        format_bytes(p.logical_bytes),
                        format_bytes(p.unique_reclaimable_bytes),
                    );
                }
            }
            println!("\nTier 2 — Project Workspaces (loom.lock roots):");
            if s.tier2_workspaces.is_empty() {
                println!("  (none)");
            } else {
                for w in &s.tier2_workspaces {
                    let (status, detail) = match &w.state {
                        WorkspaceLockState::Live => ("live      ", None),
                        WorkspaceLockState::Unreadable { reason } => {
                            ("unreadable", Some(reason.as_str()))
                        }
                        WorkspaceLockState::Stale => ("stale     ", None),
                    };
                    println!(
                        "  [{status}] {} ({} artifact(s))  files: {:>10}  only here: {:>10}",
                        w.lockfile_path.display(),
                        w.artifact_count,
                        format_bytes(w.logical_bytes),
                        format_bytes(w.unique_reclaimable_bytes),
                    );
                    if let Some(reason) = detail {
                        println!("               kept safely until Loom can read it ({reason})");
                    }
                }
            }
            println!("\nTier 3 — Budget-Evictable Cache:");
            if s.tier3_cache.is_empty() {
                println!("  (none)");
            } else {
                for c in &s.tier3_cache {
                    let band = if c.origin == "remote_recipe" {
                        "Band A"
                    } else {
                        "Band B"
                    };
                    println!(
                        "  [{band}] {} ({})  files: {:>10}  only here: {:>10}",
                        c.snapshot_id,
                        c.origin,
                        format_bytes(c.logical_bytes),
                        format_bytes(c.unique_reclaimable_bytes),
                    );
                }
            }
        }
        Command::Verify => {
            let r = verify_store(&paths)?;
            println!(
                "Store verified cleanly: {} objects, {} chunks, {} .meta exports.",
                r.objects_checked, r.chunks_checked, r.meta_files_checked
            );
        }
        Command::Gc {
            dry_run,
            cache_budget,
            prune_cache,
        } => {
            let budget_override = match cache_budget {
                Some(ref s) => Some(parse_byte_size(s)?),
                None => None,
            };
            let r = gc_three_tier(
                &paths,
                GcOptions {
                    dry_run,
                    cache_budget_override: budget_override,
                    prune_cache,
                    ..Default::default()
                },
            )?;
            let prune_phrase = if dry_run {
                format!("{} stale lockfile row(s) would be pruned", r.stale_lockfile_rows_pruned)
            } else {
                format!("{} stale lockfile row(s) pruned", r.stale_lockfile_rows_pruned)
            };
            let evict_verb = if dry_run { "would evict" } else { "evicted" };
            let retain_verb = if dry_run { "would retain" } else { "retained" };
            let remove_verb = if dry_run { "Would remove" } else { "Removed" };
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
                r.base.snapshots_removed,
                r.base.objects_removed,
                r.base.chunks_removed,
                format_bytes(r.base.bytes_freed),
                r.base.stale_meta_removed,
            );
        }
        Command::Recover {
            dry_run,
            ack_manual,
        } => {
            if let Some(op_uuid) = ack_manual {
                ack_manual_recovery(&paths, &op_uuid)?;
                println!("Dismissed ambiguous recovery journal `{op_uuid}`.");
            } else {
                let actions = recover_command(&paths, dry_run)?;
                if actions.is_empty() {
                    println!("No pending sync recovery journals.");
                } else {
                    let mut first_ambiguous: Option<loom::error::LoomError> = None;
                    for a in actions {
                        match a {
                            RecoveryAction::AbortedOriginalIntact { op_uuid, target } => {
                                if dry_run {
                                    println!(
                                        "[State 1] {op_uuid}: original intact at `{}` (would clean stage and journal)",
                                        target.display()
                                    );
                                } else {
                                    println!(
                                        "[State 1] {op_uuid}: original intact at `{}` (cleaned stage)",
                                        target.display()
                                    );
                                }
                            }
                            RecoveryAction::RestoredBackup { op_uuid, target } => {
                                if dry_run {
                                    println!(
                                        "[State 2] {op_uuid}: would restore backup to `{}`",
                                        target.display()
                                    );
                                } else {
                                    println!(
                                        "[State 2] {op_uuid}: restored backup to `{}`",
                                        target.display()
                                    );
                                }
                            }
                            RecoveryAction::FinalizedInstalledStage {
                                op_uuid,
                                target,
                                snapshot_id,
                            } => {
                                if dry_run {
                                    println!(
                                        "[State 3a] {op_uuid}: would finalize `{}` (snapshot {snapshot_id})",
                                        target.display()
                                    );
                                } else {
                                    println!(
                                        "[State 3a] {op_uuid}: finalized `{}` (snapshot {snapshot_id})",
                                        target.display()
                                    );
                                }
                            }
                            RecoveryAction::ResumedBackupCleanup { op_uuid, target } => {
                                if dry_run {
                                    println!(
                                        "[State 3b] {op_uuid}: would finish backup cleanup for `{}`",
                                        target.display()
                                    );
                                } else {
                                    println!(
                                        "[State 3b] {op_uuid}: completed backup cleanup for `{}`",
                                        target.display()
                                    );
                                }
                            }
                            RecoveryAction::Ambiguous {
                                op_uuid,
                                summary,
                                help,
                            } => {
                                if dry_run {
                                    println!(
                                        "[State 4] {op_uuid}: ambiguous — would keep all directories untouched ({summary})"
                                    );
                                } else {
                                    println!(
                                        "[State 4] {op_uuid}: ambiguous — kept all directories untouched ({summary})"
                                    );
                                }
                                if first_ambiguous.is_none() {
                                    first_ambiguous =
                                        Some(loom::error::LoomError::AmbiguousRecovery {
                                            op_uuid,
                                            summary,
                                            help,
                                        });
                                }
                            }
                        }
                    }
                    if let Some(err) = first_ambiguous {
                        return Err(err.into());
                    }
                }
            }
        }
        Command::Catalog { action } => match action {
            CatalogCommand::Rebuild => {
                let lock = paths.acquire_exclusive()?;
                let r = rebuild_catalog(&paths, &lock)?;
                println!(
                    "Rebuilt catalog.sqlite: {} snapshots, {} objects, {} active pins, {} reserved sync pins.",
                    r.snapshots_restored,
                    r.objects_restored,
                    r.pins_restored,
                    r.reserved_pins_replayed
                );
            }
        },
    }

    Ok(())
}
