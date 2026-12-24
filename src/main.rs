use std::path::PathBuf;

use anstyle::{AnsiColor, Style};
use clap::{Parser, Subcommand, builder::Styles};
use miette::Result;

use loom::catalog::{StorePaths, rebuild_catalog};
use loom::ops::{
    CheckoutOptions, checkout, ingest_directory, pin_artifact, unpin_artifact, verify_store,
};
use loom::recipe::{format_bytes, parse_byte_size};
use loom::retention::{
    FetchOptions, GcOptions, LockOptions, fetch_manifest, gc_three_tier, lock_manifest,
    store_status,
};
use loom::sync::{
    RecoveryAction, SyncOptions, ack_manual_recovery, recover_command, sync_directory,
};

fn cli_styles() -> Styles {
    Styles::styled()
        .header(Style::new().bold().fg_color(Some(AnsiColor::Cyan.into())))
        .usage(Style::new().bold().fg_color(Some(AnsiColor::Cyan.into())))
        .literal(Style::new().bold().fg_color(Some(AnsiColor::Green.into())))
        .placeholder(Style::new().fg_color(Some(AnsiColor::Yellow.into())))
}

#[derive(Parser)]
#[command(
    name = "loom",
    version,
    about = "Portable, daemonless, content-addressable artifact store",
    styles = cli_styles()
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
        /// Fail closed if `loom.lock` is missing or drifted from `loom.toml`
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
        /// Fail closed if `loom.lock` is missing or drifted from `loom.toml`
        #[arg(long)]
        frozen: bool,
        /// Hash cloned single-chunk files to verify content in userspace
        #[arg(long)]
        verify: bool,
    },
    /// In-place crash-recoverable round trip of a local directory through the chunk store
    Sync {
        /// Local quiescent directory to sync
        dir: PathBuf,
        /// Pin the synced snapshot under a durable Tier 1 name
        #[arg(long)]
        name: Option<String>,
        /// Allow dropping Class 2/3 non-canonical host metadata (logged to stderr)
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
        /// Report journal states without modifying files or catalog
        #[arg(long)]
        dry_run: bool,
        /// Dismiss an ambiguous (State 4) journal after manual resolution
        #[arg(long, value_name = "OP_UUID")]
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
                "Ingested: {} files, {} dirs, {} symlinks | {} logical B ({} new B, {} reused B) in {} ms",
                r.files,
                r.directories,
                r.symlinks,
                r.logical_bytes,
                r.new_chunk_bytes,
                r.reused_chunk_bytes,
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
                "Synced ({:?}): {} logical B ({} new B, {} reused B) | {} cloned ({} B), {} copied ({} B), {} assembled ({} B) in {} ms",
                r.swap_strategy,
                r.logical_bytes,
                r.new_chunk_bytes,
                r.reused_chunk_bytes,
                r.checkout.cloned_files,
                r.checkout.cloned_bytes,
                r.checkout.copied_files,
                r.checkout.copied_bytes,
                r.checkout.assembled_files,
                r.checkout.assembled_bytes,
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
            println!(
                "Physical chunks: {} ({}) | Tier 1: {} | Tier 2: {} | Tier 3 evictable: {} / {} budget",
                s.total_chunk_count,
                format_bytes(s.total_physical_chunk_bytes),
                format_bytes(s.tier1_protected_bytes),
                format_bytes(s.tier2_protected_bytes),
                format_bytes(s.tier3_evictable_bytes),
                format_bytes(s.cache_budget_bytes),
            );
            println!("\nTier 1 — Explicit Pins (never auto-evicted):");
            if s.tier1_pins.is_empty() {
                println!("  (none)");
            } else {
                for p in &s.tier1_pins {
                    let label = p.name.as_deref().unwrap_or("<unnamed>");
                    println!(
                        "  {label:<24} {} [{}]  logical: {:>10}  unique/reclaimable: {:>10}",
                        p.snapshot_id,
                        p.state,
                        format_bytes(p.logical_bytes),
                        format_bytes(p.unique_reclaimable_bytes),
                    );
                }
            }
            println!("\nTier 2 — Live Project Workspaces (loom.lock roots):");
            if s.tier2_workspaces.is_empty() {
                println!("  (none)");
            } else {
                for w in &s.tier2_workspaces {
                    let status = if w.live { "live " } else { "stale" };
                    println!(
                        "  [{status}] {} ({} artifact(s))  logical: {:>10}  unique/reclaimable: {:>10}",
                        w.lockfile_path.display(),
                        w.artifact_count,
                        format_bytes(w.logical_bytes),
                        format_bytes(w.unique_reclaimable_bytes),
                    );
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
                        "  [{band}] {} ({})  logical: {:>10}  unique/reclaimable: {:>10}",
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
            let verb = if dry_run { "Would remove" } else { "Removed" };
            println!(
                "Protected: {} Tier 1 root(s), {} live lockfile(s) ({} stale lockfile row(s) pruned)",
                r.tier1_roots, r.tier2_live_lockfiles, r.stale_lockfile_rows_pruned
            );
            println!(
                "Tier 3 cache: {} -> {} (budget {}); evicted {} Band A, {} Band B; retained {}",
                format_bytes(r.evictable_bytes_before),
                format_bytes(r.evictable_bytes_after),
                format_bytes(r.budget_bytes),
                r.tier3_band_a_evicted,
                r.tier3_band_b_evicted,
                r.tier3_retained,
            );
            println!(
                "{verb}: {} snapshots, {} objects, {} chunks ({}), {} stale .meta files.",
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
                    for a in actions {
                        match a {
                            RecoveryAction::AbortedOriginalIntact { op_uuid, target } => {
                                println!("[State 1] {op_uuid}: original intact at `{}` (cleaned stage)", target.display());
                            }
                            RecoveryAction::RestoredBackup { op_uuid, target } => {
                                println!("[State 2] {op_uuid}: restored backup to `{}`", target.display());
                            }
                            RecoveryAction::FinalizedInstalledStage { op_uuid, target, snapshot_id } => {
                                println!("[State 3a] {op_uuid}: finalized `{}` (snapshot {snapshot_id})", target.display());
                            }
                            RecoveryAction::ResumedBackupCleanup { op_uuid, target } => {
                                println!("[State 3b] {op_uuid}: completed backup cleanup for `{}`", target.display());
                            }
                            RecoveryAction::Ambiguous { op_uuid, summary, help } => {
                                return Err(loom::error::LoomError::AmbiguousRecovery {
                                    op_uuid,
                                    summary,
                                    help,
                                }
                                .into());
                            }
                        }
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
