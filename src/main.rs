use std::path::PathBuf;

use anstyle::{AnsiColor, Style};
use clap::{Parser, Subcommand, builder::Styles};
use miette::Result;

use loom::catalog::{StorePaths, rebuild_catalog};
use loom::ops::{
    CheckoutOptions, checkout, gc_store, ingest_directory, pin_artifact, unpin_artifact,
    verify_store,
};
use loom::sync::{RecoveryAction, SyncOptions, ack_manual_recovery, recover_command, sync_directory};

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
        /// Artifact reference (`<pin>`, `<snapshot_id>`, `blake3:<hex>`, `pin:<name>`, optionally `:<subpath>`)
        reference: String,
        /// Destination path (must not exist or must be an empty directory)
        target: PathBuf,
        /// Forbid network access
        #[arg(long)]
        offline: bool,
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
    /// Pin an existing snapshot or tree in Tier 1 (never auto-evicted)
    Pin {
        /// Reference to pin (`snap_...`, pin name, or tree digest)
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
    /// Verify catalog objects, chunk blobs, and `.meta` exports against BLAKE3 digests
    Verify,
    /// Collect unreachable snapshots, objects, and chunk blobs
    Gc {
        /// Preview what would be removed without modifying the store
        #[arg(long)]
        dry_run: bool,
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
            offline,
            verify,
        } => {
            let r = checkout(
                &paths,
                &reference,
                &target,
                CheckoutOptions { offline, verify },
            )?;
            println!("Checked out: {} -> {}", r.root_tree_digest, target.display());
            println!(
                "Materialized: {} cloned ({} B), {} copied ({} B), {} assembled ({} B), {} empty, {} symlinks in {} ms",
                r.cloned_files,
                r.cloned_bytes,
                r.copied_files,
                r.copied_bytes,
                r.assembled_files,
                r.assembled_bytes,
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
        Command::Verify => {
            let r = verify_store(&paths)?;
            println!(
                "Store verified cleanly: {} objects, {} chunks, {} .meta exports.",
                r.objects_checked, r.chunks_checked, r.meta_files_checked
            );
        }
        Command::Gc { dry_run } => {
            let r = gc_store(&paths, dry_run)?;
            let verb = if dry_run { "Would remove" } else { "Removed" };
            println!(
                "{verb}: {} snapshots, {} objects, {} chunks ({} B), {} stale .meta files.",
                r.snapshots_removed,
                r.objects_removed,
                r.chunks_removed,
                r.bytes_freed,
                r.stale_meta_removed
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
