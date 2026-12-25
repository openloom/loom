use std::io::{self, IsTerminal, Write};

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};

use crate::accounting::{CleanupPreview, RetentionAnalysis, RootId};
use crate::error::{LoomError, Result};
use crate::recipe::format_bytes;

struct SelectableRow {
    kind: &'static str,
    root_id: Option<RootId>, // `None` represents the synthetic Tier 3 cache toggle
    label: String,
    exclusive_bytes: u64,
    note: Option<String>,
    selected: bool,
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let guard = Self;
        let mut out = io::stdout();
        execute!(out, EnterAlternateScreen, Hide)?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut out = io::stdout();
        let _ = execute!(out, Show, LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

/// Pure formatter for the exact non-destructive realization steps printed when the user
/// presses `Enter` in `loom gc --interactive` (RFC 0006 §Guide).
pub fn format_realization_steps(
    analysis: &RetentionAnalysis,
    selected_roots: &[RootId],
    prune_cache: bool,
) -> String {
    let preview = analysis.preview_drop(selected_roots, prune_cache);
    let mut lines: Vec<String> = Vec::new();
    lines.push("To realize this selection (no changes were made):".to_owned());

    let mut step = 1usize;

    // 1. Explicit active Tier 1 pins to unpin (deduplicating snapshot-wide unnamed unpins
    //    and warning when an unnamed unpin would also remove unselected sibling active pins).
    let mut pin_cmds: Vec<String> = Vec::new();
    let mut seen_cmds: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut multi_pin_warnings: Vec<String> = Vec::new();
    let selected_pin_ids: std::collections::HashSet<i64> = selected_roots
        .iter()
        .filter_map(|r| match r {
            RootId::Pin { pin_id } => Some(*pin_id),
            _ => None,
        })
        .collect();

    for rid in selected_roots {
        if let RootId::Pin { pin_id } = rid
            && let Some(p) = analysis.pins.iter().find(|p| p.pin_id == *pin_id)
        {
            if p.state != "active" {
                continue;
            }
            let cmd = match &p.name {
                Some(name) => format!("loom unpin {name}"),
                None => {
                    let unselected_siblings: Vec<String> = analysis
                        .pins
                        .iter()
                        .filter(|other| {
                            other.snapshot_id == p.snapshot_id
                                && other.state == "active"
                                && !selected_pin_ids.contains(&other.pin_id)
                        })
                        .map(|other| {
                            other
                                .name
                                .clone()
                                .unwrap_or_else(|| format!("pin#{}", other.pin_id))
                        })
                        .collect();
                    if !unselected_siblings.is_empty() {
                        multi_pin_warnings.push(format!(
                            "Warning: `loom unpin {}` removes ALL active pins on that snapshot (including unselected: {}).",
                            p.snapshot_id,
                            unselected_siblings.join(", ")
                        ));
                    }
                    format!("loom unpin {}", p.snapshot_id)
                }
            };
            if seen_cmds.insert(cmd.clone()) {
                pin_cmds.push(cmd);
            }
        }
    }
    if !pin_cmds.is_empty() {
        lines.push(format!("  {step}. Remove selected Tier 1 pin(s):"));
        for cmd in pin_cmds {
            lines.push(format!("       {cmd}"));
        }
        for warn in multi_pin_warnings {
            lines.push(format!("       {warn}"));
        }
        step += 1;
    }

    // 2. Workspace lockfiles (Loom never deletes user repository files)
    let mut ws_paths = Vec::new();
    for rid in selected_roots {
        if let RootId::Workspace { lockfile_path } = rid {
            ws_paths.push(lockfile_path.display().to_string());
        }
    }
    if !ws_paths.is_empty() {
        lines.push(format!(
            "  {step}. Remove or update these workspace lockfiles (Loom does not delete your project files):"
        ));
        for wp in ws_paths {
            lines.push(format!("       {wp}"));
        }
        step += 1;
    }

    // 3. Final `loom gc` command
    let gc_cmd = if prune_cache {
        "loom gc --prune-cache"
    } else {
        "loom gc"
    };
    lines.push(format!(
        "  {step}. Run `{gc_cmd}` to prune stale lockfile rows and remove newly unreachable stored chunk payloads ({}).",
        format_bytes(preview.newly_unreachable_bytes)
    ));
    if !prune_cache && preview.newly_demoted_to_cache_bytes > 0 {
        lines.push(format!(
            "     (Add `--prune-cache` to also remove {} newly demoted to Tier 3 cache plus any other evictable cache.)",
            format_bytes(preview.newly_demoted_to_cache_bytes)
        ));
    }
    if !preview.blocked_by_unreadable_journals.is_empty() {
        lines.push(format!(
            "  Note: {} unreadable sync journal(s) currently block `loom gc`; resolve them with `loom recover` first.",
            preview.blocked_by_unreadable_journals.len()
        ));
    }
    lines.push(
        "Note: Deleting chunk blobs removes the store's copy; OS free space may lag if CoW checkouts still hold those extents."
            .to_owned(),
    );
    lines.join("\n")
}

/// Launch the opt-in read-only terminal "what-if" cleanup selector (`loom gc --interactive` / `-i`).
/// Strictly refuses to launch without an interactive TTY and never mutates any files.
pub fn run_interactive_cleanup_preview(analysis: &RetentionAnalysis) -> Result<Option<String>> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(LoomError::SyncPrecondition {
            path: analysis.store_root.clone(),
            reason: "`loom gc --interactive` requires an interactive terminal (TTY)".to_owned(),
            help: Some(
                "Use `loom gc --dry-run --what-if-drop <root>... [--json]` for non-interactive previews."
                    .to_owned(),
            ),
        });
    }

    let mut rows: Vec<SelectableRow> = Vec::new();
    for ws in &analysis.workspaces {
        if ws.retention != "stale" {
            rows.push(SelectableRow {
                kind: "workspace",
                root_id: Some(ws.root_id.clone()),
                label: ws.lockfile_path.clone(),
                exclusive_bytes: ws.partition.exclusive_bytes,
                note: ws
                    .unreadable_reason
                    .as_ref()
                    .map(|r| format!("[unreadable: {r}]")),
                selected: false,
            });
        }
    }
    for pin in &analysis.pins {
        // Reserved pins are owned by in-flight `loom sync` journals and cannot be unpinned directly.
        if pin.state != "active" {
            continue;
        }
        let label = pin
            .name
            .clone()
            .unwrap_or_else(|| pin.snapshot_id.clone());
        rows.push(SelectableRow {
            kind: "pin",
            root_id: Some(pin.root_id.clone()),
            label,
            exclusive_bytes: pin.partition.exclusive_bytes,
            note: pin.reason.as_ref().map(|r| format!("\"{r}\"")),
            selected: false,
        });
    }
    if !analysis.cache.is_empty() {
        let cache_excl: u64 = analysis.tier3_evictable_bytes;
        rows.push(SelectableRow {
            kind: "cache",
            root_id: None,
            label: format!("Tier 3 evictable cache ({} snapshot(s))", analysis.cache.len()),
            exclusive_bytes: cache_excl,
            note: None,
            selected: false,
        });
    }

    if rows.is_empty() {
        return Ok(Some(
            "No active pins, workspaces, or Tier 3 cache snapshots to preview.".to_owned(),
        ));
    }

    let _guard = TerminalGuard::enter()?;
    let mut cursor = 0usize;
    let mut prune_cache = false;

    loop {
        let selected_roots: Vec<RootId> = rows
            .iter()
            .filter(|r| r.selected)
            .filter_map(|r| r.root_id.clone())
            .collect();
        let effective_prune = prune_cache
            || rows
                .iter()
                .any(|r| r.root_id.is_none() && r.selected);
        let preview = analysis.preview_drop(&selected_roots, effective_prune);

        draw_frame(&rows, cursor, &preview, effective_prune)?;

        if let Event::Key(key) = event::read()? {
            if key.kind != KeyEventKind::Press {
                continue;
            }
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => return Ok(None),
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(None);
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    cursor = cursor.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if cursor + 1 < rows.len() {
                        cursor += 1;
                    }
                }
                KeyCode::Char(' ') => {
                    rows[cursor].selected = !rows[cursor].selected;
                    if rows[cursor].root_id.is_none() {
                        prune_cache = rows[cursor].selected;
                    }
                }
                KeyCode::Char('c') => {
                    prune_cache = !prune_cache;
                    for r in &mut rows {
                        if r.root_id.is_none() {
                            r.selected = prune_cache;
                        }
                    }
                }
                KeyCode::Enter => {
                    let out = if selected_roots.is_empty() && !effective_prune {
                        "No roots selected (no changes were made).".to_owned()
                    } else {
                        format_realization_steps(analysis, &selected_roots, effective_prune)
                    };
                    return Ok(Some(out));
                }
                _ => {}
            }
        }
    }
}

fn draw_frame(
    rows: &[SelectableRow],
    cursor: usize,
    preview: &CleanupPreview,
    prune_cache: bool,
) -> io::Result<()> {
    let mut out = io::stdout();
    execute!(out, Clear(ClearType::All), MoveTo(0, 0))?;
    write!(
        out,
        "What-if cleanup preview (read-only - nothing is deleted or modified)\r\n\
         Up/Down: move   Space: toggle root   c: toggle prune-cache ({})   Enter: print commands   q: quit\r\n\r\n",
        if prune_cache { "on" } else { "off" }
    )?;

    for (i, r) in rows.iter().enumerate() {
        let ptr = if i == cursor { ">" } else { " " };
        let mark = if r.selected { "x" } else { " " };
        let note = r
            .note
            .as_deref()
            .map(|n| format!("  {n}"))
            .unwrap_or_default();
        write!(
            out,
            "{ptr} [{mark}] {:<9} {:<44} only here: {:>10}{note}\r\n",
            r.kind,
            r.label,
            format_bytes(r.exclusive_bytes),
        )?;
    }

    write!(
        out,
        "\r\nSelected union ({} root(s){}):\r\n",
        preview.selected_roots.len(),
        if prune_cache { " + prune cache" } else { "" }
    )?;
    write!(
        out,
        "  Newly unreachable (eligible for `loom gc`): {:>10} ({} chunks)\r\n",
        format_bytes(preview.newly_unreachable_bytes),
        preview.newly_unreachable_chunks
    )?;
    write!(
        out,
        "  Newly demoted to Tier 3 cache:              {:>10}\r\n",
        format_bytes(preview.newly_demoted_to_cache_bytes)
    )?;
    write!(
        out,
        "  Still protected outside selection:          {:>10} ({} other protected root(s))\r\n",
        format_bytes(preview.still_protected_bytes),
        preview.blocking_protected_roots.len()
    )?;
    if !preview.blocked_by_unreadable_journals.is_empty() {
        write!(
            out,
            "  Warning: {} unreadable sync journal(s) currently block `loom gc`.\r\n",
            preview.blocked_by_unreadable_journals.len()
        )?;
    }
    out.flush()
}
