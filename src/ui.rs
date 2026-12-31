//! Terminal rendering from the client's task and screen snapshots. Frames are
//! buffered, wrapped in one synchronized update, and written only when they
//! differ from the previous frame.

use std::{
    borrow::Cow,
    io::{self, Write},
    time::Duration,
};

use crossterm::{
    cursor::{Hide, MoveTo, Show},
    queue,
    style::{Attribute, Color, Print, SetAttribute, SetBackgroundColor},
    terminal::{BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate},
};

use unicode_width::UnicodeWidthStr;

use crate::{
    app::{App, DirKind, GroupMode, JUMP_HINT, Mode, Row, SessionPage, SpawnPage, Target},
    bar::{Element, fit},
    editbuf::EditBuffer,
    format::{pad, rel_time, truncate},
    path,
    protocol::{Lifecycle, Preview, PreviewSource, RecoveryEntry, TaskView},
    selection::Selection,
};

/// Paint the current mode's frame, returning whether bytes were written.
pub fn render(out: &mut impl Write, app: &mut App) -> io::Result<bool> {
    let mut buf: Vec<u8> = Vec::with_capacity(app.cols as usize * app.rows as usize * 3 + 128);
    // DECSET 2026 around the whole frame
    queue!(buf, BeginSynchronizedUpdate)?;
    // Render `Attached` and `Disconnected` without a dashboard. Start every other mode
    // from the dashboard and add an overlay where needed. Keep this match exhaustive
    // so the compiler requires a rendering choice for each new `Mode`.
    type Layer = fn(&mut Vec<u8>, &App) -> io::Result<()>;
    let (base, overlay): (Layer, Option<Layer>) = match app.mode {
        Mode::Attached => (render_attached, None),
        Mode::Disconnected => (render_disconnected, None),
        Mode::Peek | Mode::Jump { from_peek: true } => (render_dashboard, Some(render_peek)),
        Mode::PickDir => (render_dashboard, Some(render_pickdir)),
        Mode::PickGroup(_) => (render_dashboard, Some(render_pickgroup)),
        Mode::Find => (render_dashboard, Some(render_find)),
        Mode::Guide => (render_dashboard, Some(render_guide)),
        Mode::LoadSession => (render_dashboard, Some(render_session_picker)),
        Mode::Spawn if app.spawn_page == SpawnPage::Agent => {
            (render_dashboard, Some(render_agent_page))
        }
        Mode::Dashboard
        | Mode::Jump { from_peek: false }
        | Mode::Spawn
        | Mode::SaveSession
        | Mode::Rename(_) => (render_dashboard, None),
    };
    base(&mut buf, app)?;
    if let Some(overlay) = overlay {
        overlay(&mut buf, app)?;
    }
    queue!(buf, EndSynchronizedUpdate)?;
    // Repaint only on change: a stable frame (idle tasks, no input) is a no-op,
    // so there is nothing to flicker and nothing to burn CPU on.
    if buf == app.last_frame {
        return Ok(false);
    }
    out.write_all(&buf)?;
    out.flush()?;
    app.last_frame = buf;
    Ok(true)
}

fn put(out: &mut impl Write, y: u16, s: &str, cols: usize) -> io::Result<()> {
    queue!(out, MoveTo(0, y), Print(pad(s, cols)))
}

fn dim(out: &mut impl Write, y: u16, s: &str, cols: usize) -> io::Result<()> {
    queue!(
        out,
        MoveTo(0, y),
        SetAttribute(Attribute::Dim),
        Print(pad(s, cols)),
        SetAttribute(Attribute::Reset)
    )
}

/// Paint a full-width highlight line: use reverse video with host-terminal
/// focus and a muted dark-grey background without it.
fn highlight(out: &mut impl Write, y: u16, s: &str, cols: usize, focused: bool) -> io::Result<()> {
    queue!(out, MoveTo(0, y))?;
    if focused {
        queue!(out, SetAttribute(Attribute::Reverse))?;
    } else {
        queue!(out, SetBackgroundColor(Color::DarkGrey))?;
    }
    queue!(out, Print(pad(s, cols)), SetAttribute(Attribute::Reset))
}

fn render_dashboard(out: &mut impl Write, app: &App) -> io::Result<()> {
    let cols = app.cols as usize;
    let rows = app.rows;

    queue!(out, Hide, MoveTo(0, 0))?;

    // List region: rows 2..=list_bottom. Command line and footer sit below.
    // Scroll over section and task rows together to keep the selection visible.
    let list_top = 2u16;
    let list_bottom = rows.saturating_sub(3);
    let height = (usize::from(list_bottom) + 1).saturating_sub(usize::from(list_top));
    let list = app.list_rows();
    let sel_row = app.selected_row(&list);
    let (start, count) = scroll_window(sel_row.unwrap_or(0), list.len(), height);

    // When the list is clipped, say where the selection sits in the fleet (task
    // position, not row position: section headers don't count).
    let position = sel_row.filter(|_| list.len() > height).map(|s| {
        let pos = list[..=s]
            .iter()
            .filter(|r| matches!(r, Row::Task(_)))
            .count();
        format!("{pos}/{}", app.views.len())
    });
    queue!(out, MoveTo(0, 0))?;
    let mut blank = cols;
    for (text, attr) in header_runs(
        &app.views,
        app.group_mode,
        !app.daemon_backed,
        position,
        cols,
    ) {
        blank -= text.width();
        // Reset between runs so Bold and Dim are not stacked.
        queue!(
            out,
            SetAttribute(attr),
            Print(text),
            SetAttribute(Attribute::Reset)
        )?;
    }
    queue!(out, Print(" ".repeat(blank)))?;
    put(out, 1, "", cols)?;

    let mut y = list_top;
    for row in &list[start..start + count] {
        match row {
            Row::Section(label) => dim(out, y, &format!("  {label}"), cols)?,
            Row::Task(ti) => {
                let v = &app.views[*ti];
                let label = app.jump_label(v.id);
                if app.selected_id == Some(v.id) {
                    let row = task_row(v, label, cols);
                    highlight(out, y, &row, cols, app.terminal_focused)?;
                } else if v.preview.source == PreviewSource::Marker {
                    // The marker is a placeholder, not output: dim the
                    // preview cell so it reads as metadata.
                    dim_preview_row(out, y, v, label, cols)?;
                } else {
                    put(out, y, &task_row(v, label, cols), cols)?;
                }
            }
        }
        y += 1;
    }
    while y <= list_bottom {
        put(out, y, "", cols)?;
        y += 1;
    }

    // Show a prompt in input modes; otherwise show a notice, status, or key hint.
    let cmd_y = rows.saturating_sub(2);
    let cmd = cmdline(app);
    match &cmd {
        Some((line, _)) => put(out, cmd_y, line, cols)?,
        None => match transient_line(app.notice(), app.status.as_deref()) {
            Some(line) => put(out, cmd_y, &line, cols)?,
            None => dim(out, cmd_y, "  ❯ n run · @ dir · / find · s sort", cols)?,
        },
    }

    // Keep common actions visible and route the remaining bindings through `?`. In the
    // spawn prompt, use the footer for the Tab hint.
    let footer = match app.mode {
        Mode::Spawn => tab_hint("  enter run", "agents", app.agents.len()),
        Mode::Jump { .. } => format!("  {JUMP_HINT}"),
        _ => dashboard_hint(app.chord_target(), cols),
    };
    dim(out, rows.saturating_sub(1), &footer, cols)?;

    match &cmd {
        Some((_, cx)) => queue!(out, MoveTo(*cx, cmd_y), Show)?,
        None => queue!(out, Hide)?,
    }
    Ok(())
}

/// Blank columns before the header, the dashboard footer and the attached bar.
const MARGIN: usize = 2;
/// Separator between hints, and between facts in the header.
const DOT: &str = " · ";

/// Fit a bar into `cols` columns, `margin` blank ones included. Keep the margin
/// at every width: the first element starts in the same column whichever one it
/// is.
fn fit_line<K: Copy + PartialEq>(
    elements: Vec<Element<K>>,
    shed: &[K],
    elastic: Option<K>,
    margin: usize,
    cols: usize,
) -> String {
    let margin = cols.min(margin);
    let mut line = " ".repeat(margin);
    for (_, text) in fit(elements, shed, elastic, cols - margin) {
        line.push_str(&text);
    }
    line
}

/// Hints in the dashboard footer, in display order.
#[derive(Clone, Copy, PartialEq)]
enum DashboardHint {
    Select,
    Attach,
    Peek,
    Guide,
    Chord,
}

/// Build the dashboard's bottom key hint within `cols` columns. Include `Ctrl-]`
/// only with a flagship destination; omit the hint when no task is marked.
fn dashboard_hint(chord: Option<Target>, cols: usize) -> String {
    use DashboardHint::{Attach, Chord, Guide, Peek, Select};
    let mut hints = vec![
        (Select, "↑↓ select"),
        (Attach, "enter attach"),
        (Peek, "space peek"),
        (Guide, "? guide"),
    ];
    if let Some(Target::Flagship(_)) = chord {
        hints.push((Chord, "Ctrl-] flagship"));
    }
    let elements = hints
        .into_iter()
        .map(|(key, hint)| Element {
            key,
            sep: DOT,
            forms: vec![hint.to_string()],
        })
        .collect();
    // `? guide` remains: every other key is listed there.
    fit_line(elements, &[Chord, Select, Peek, Attach], None, MARGIN, cols)
}

/// Prefer an active notice over persistent status text.
fn transient_line(notice: Option<&str>, status: Option<&str>) -> Option<String> {
    notice.or(status).map(|s| format!("  {s}"))
}

/// Build a footer for a page that can switch to a sibling with Tab. Include the
/// destination name and count only when the destination has entries.
fn tab_hint(base: &str, page: &str, entries: usize) -> String {
    if entries > 0 {
        format!("{base} · tab {page} ({entries}) · esc")
    } else {
        format!("{base} · esc")
    }
}

/// The editable bottom line for the text-input modes (the rendered line and
/// the caret's display column), or `None` when the command line should show a
/// hint/status instead.
fn cmdline(app: &App) -> Option<(String, u16)> {
    let prefix = match app.mode {
        // Render the Agent input field in its panel instead.
        Mode::Spawn if app.spawn_page == SpawnPage::Agent => return None,
        Mode::Spawn => spawn_prefix(app),
        Mode::SaveSession => "  save session as: ".to_string(),
        Mode::Rename(_) => "  rename task: ".to_string(),
        _ => return None,
    };
    Some(caret_line(&prefix, &app.input, app.cols as usize))
}

/// Compose the prompt and return its caret column, clamped to the truncated
/// rendered width. Widths are terminal columns, not scalar counts.
fn caret_line(prefix: &str, buf: &EditBuffer, cols: usize) -> (String, u16) {
    let line = format!("{prefix}{}", buf.as_str());
    let cx = (prefix.width() + buf.before_caret().width()) as u16;
    let cx = cx.min(truncate(&line, cols).width() as u16);
    (line, cx)
}

/// The `❯` prompt prefix with optional directory and group destinations.
fn spawn_prefix(app: &App) -> String {
    let dir = (app.spawn_cwd != app.invocation_dir).then(|| path::abbreviate(&app.spawn_cwd));
    prompt_line(dir.as_deref(), app.spawn_group.as_deref())
}

/// Assemble the spawn prompt from its optional `▸` destination segments.
fn prompt_line(dir: Option<&str>, group: Option<&str>) -> String {
    let mut line = String::from("  ❯ ");
    for seg in [dir, group].into_iter().flatten() {
        line.push_str(seg);
        line.push_str(" ▸ ");
    }
    line
}

/// Tally live and finished tasks in this glyph order. Count stopped tasks last
/// as `N stopped` because we leave their glyph blank.
const TALLY_GLYPHS: [&str; 5] = ["●", "✻", "∙", "✓", "✗"];

/// Elements of the dashboard header, in display order.
#[derive(Clone, Copy, PartialEq)]
enum HeaderPart {
    Name,
    Tally,
    Stopped,
    Upgrades,
    Strip,
    Foreground,
    Position,
}

/// Build the header within `cols` columns, split into Bold and Dim runs: the
/// name, a `<glyph> <n>` tally per nonzero `TALLY_GLYPHS` bucket, `N stopped` and
/// `↑ N` when nonzero, the grouping strip, `foreground`, and the `position` of
/// the selection. Dim the strip except for `by` and the active mode.
///
/// Use `status_glyph` for both drawing and counting. For an agent working through
/// a quiet spell, draw and count `●` even in `Lifecycle::Idle`.
fn header_runs(
    views: &[TaskView],
    active: GroupMode,
    foreground: bool,
    position: Option<String>,
    cols: usize,
) -> Vec<(String, Attribute)> {
    use HeaderPart::{Foreground, Name, Position, Stopped, Strip, Tally, Upgrades};
    // Keep the displayed order aligned with the grouping cycle.
    const MODES: [GroupMode; 3] = [GroupMode::State, GroupMode::Dir, GroupMode::Custom];
    // Separate the counts from the name.
    const GAP: &str = "   ";

    let mut counts = [0usize; TALLY_GLYPHS.len()];
    let mut stopped = 0usize;
    let mut upgradable = 0usize;
    for v in views {
        if v.lifecycle == Lifecycle::Stopped {
            stopped += 1;
        } else if let Some(i) = TALLY_GLYPHS.iter().position(|g| *g == status_glyph(v)) {
            counts[i] += 1;
        }
        upgradable += usize::from(v.upgrade.is_some());
    }
    let tallies: Vec<String> = TALLY_GLYPHS
        .iter()
        .zip(counts)
        .filter(|&(_, n)| n > 0)
        .map(|(g, n)| format!("{g} {n}"))
        .collect();

    // Keep the count of the fleet to the last: the glyph tallies, else `N stopped`,
    // else the name, because an empty fleet has nothing to count or group.
    let remains = match (tallies.is_empty(), stopped) {
        (false, _) => Tally,
        (true, 1..) => Stopped,
        (true, 0) => Name,
    };
    // Shorten the strip to the active mode before the counts go. The name goes
    // early: it carries no information.
    let mut shed = vec![Strip, Stopped, Name, Upgrades, Strip, Position, Foreground];
    shed.retain(|part| *part != remains);

    let when = |on: bool, text: String| Vec::from_iter(on.then_some(text));
    let elements = [
        (Name, "", vec!["fleetcom".to_string()]),
        (Tally, GAP, when(!tallies.is_empty(), tallies.join("  "))),
        (
            Stopped,
            if tallies.is_empty() { GAP } else { DOT },
            when(stopped > 0, format!("{stopped} stopped")),
        ),
        // Use the wider gap because we already counted these rows by glyph.
        (
            Upgrades,
            GAP,
            when(upgradable > 0, format!("↑ {upgradable}")),
        ),
        (
            Strip,
            "      ",
            vec![
                format!("by {}", MODES.map(GroupMode::label).join(DOT)),
                format!("by {}", active.label()),
            ],
        ),
        // The daemon is the unmarked default: call out only the ephemeral mode.
        (Foreground, DOT, when(foreground, "foreground".to_string())),
        (Position, DOT, Vec::from_iter(position)),
    ]
    .map(|(key, sep, forms)| Element { key, sep, forms });

    let margin = cols.min(MARGIN);
    let mut runs = Vec::new();
    let mut bold = " ".repeat(margin);
    for (part, text) in fit(elements.into(), &shed, None, cols - margin) {
        if part == Strip
            && let Some((gap, modes)) = text.split_once("by ")
        {
            runs.push((format!("{bold}{gap}by "), Attribute::Bold));
            bold.clear();
            for (i, mode) in modes.split(DOT).enumerate() {
                if i > 0 {
                    runs.push((DOT.to_string(), Attribute::Dim));
                }
                let attr = if mode == active.label() {
                    Attribute::Bold
                } else {
                    Attribute::Dim
                };
                runs.push((mode.to_string(), attr));
            }
        } else {
            bold.push_str(&text);
        }
    }
    runs.push((bold, Attribute::Bold));
    runs.retain(|(text, _)| !text.is_empty());
    runs
}

/// A task's display label: its custom name when set, else the literal command.
fn display_label(v: &TaskView) -> &str {
    v.name.as_deref().unwrap_or(&v.command)
}

/// Attached-bar title: name and command when named, otherwise the command alone.
fn attached_title(v: &TaskView) -> String {
    match &v.name {
        Some(n) => format!("{n} · {}", v.command),
        None => v.command.clone(),
    }
}

/// How long a task has been in its current state: time since the current stretch of
/// output began when active, since the last output when idle, or since exit when
/// finished. `None` for a stopped task, which has no run to measure, and for a missing
/// timestamp: another state's timestamp would answer a different question.
fn row_age(v: &TaskView) -> Option<Duration> {
    match v.lifecycle {
        Lifecycle::Active => v.active_ago,
        Lifecycle::Idle => v.quiet_ago,
        Lifecycle::Ok | Lifecycle::Failed => v.finished_ago,
        Lifecycle::Stopped => None,
    }
}

/// A task's lifecycle glyph, shared by the dashboard row and the `/` palette.
/// Use the agent-reported turn status to choose the glyph: an agent can keep thinking
/// past the idle window without writing output. Select adapters by command word so
/// hand-typed agent commands get the same glyph as Agent-page launches. Leave the
/// glyph blank for a stopped row: no process has run under it.
fn status_glyph(v: &TaskView) -> &'static str {
    match v.lifecycle {
        Lifecycle::Active | Lifecycle::Idle if v.preview.working => "●",
        Lifecycle::Active => "✻",
        Lifecycle::Idle => "∙",
        Lifecycle::Ok => "✓",
        Lifecycle::Failed => "✗",
        Lifecycle::Stopped => " ",
    }
}

/// Shared display-column budget for task labels in the dashboard title cell
/// and the attached bar's `Ctrl-]` return hint. Truncate at the same point in both.
fn title_width(cols: usize) -> usize {
    26.min(cols / 3)
}

/// Split a task row into leading, preview, and time cells to style the preview
/// independently. Pad each cell to its column budget for a total of `cols`.
/// Draw `label` in place of `◆` when provided.
fn task_row_parts(v: &TaskView, label: Option<char>, cols: usize) -> (String, String, String) {
    // Place marks at the left of the two-column indent, tag before flag.
    // Pad unused columns to keep the status glyph and later cells aligned.
    // Keep the digit visible on a task untagged since arming because the user
    // can still jump to it.
    let tag = (v.tagged || label.is_some(), label.unwrap_or('◆'));
    let marks: String = [tag, (v.flagship, '⚑')]
        .into_iter()
        .filter_map(|(on, c)| on.then_some(c))
        .collect();
    let glyph = status_glyph(v);
    // Leave the age cell blank for a stopped row; use its columns for the preview.
    // Draw `↑` beside the age because a tagged flagship uses both leading mark columns.
    // Take two columns from the preview to keep all ages aligned at the right edge.
    let upgrade = if v.upgrade.is_some() { "↑ " } else { "" };
    let time = format!("{upgrade}{}", row_age(v).map(rel_time).unwrap_or_default());
    let title_w = title_width(cols);

    // marks(2) glyph(1) sp(1) title(title_w) sp(1) preview(prev_w) sp(1) time
    let used = 2 + 1 + 1 + title_w + 1 + 1 + time.width();
    let prev_w = cols.saturating_sub(used);
    (
        format!(
            "{}{glyph} {} ",
            pad(&marks, 2),
            pad(display_label(v), title_w)
        ),
        pad(&v.preview.text, prev_w),
        format!(" {time}"),
    )
}

fn task_row(v: &TaskView, label: Option<char>, cols: usize) -> String {
    let (lead, preview, time) = task_row_parts(v, label, cols);
    format!("{lead}{preview}{time}")
}

/// Paint a task row with only its padded preview cell dimmed.
fn dim_preview_row(
    out: &mut impl Write,
    y: u16,
    v: &TaskView,
    label: Option<char>,
    cols: usize,
) -> io::Result<()> {
    // Clamp each styled cell to the display columns still available.
    let (lead, preview, time) = task_row_parts(v, label, cols);
    let lead = truncate(&lead, cols);
    let mut rem = cols - lead.width();
    let preview = truncate(&preview, rem);
    rem -= preview.width();
    queue!(
        out,
        MoveTo(0, y),
        Print(lead),
        SetAttribute(Attribute::Dim),
        Print(preview),
        SetAttribute(Attribute::Reset),
        Print(pad(&time, rem))
    )
}

/// Build a labeled overlay top border exactly `inner_w` display columns wide.
fn top_border(label: &str, inner_w: usize) -> String {
    let mut border = format!("─ {} ", truncate(label, inner_w.saturating_sub(4)));
    let w = border.width();
    if w < inner_w {
        border.extend(std::iter::repeat_n('─', inner_w - w));
    }
    border
}

/// Centered overlay with a labeled border, padded body, and dim footer.
struct Overlay<'a> {
    /// Box dimensions including borders: columns, then rows.
    bw: usize,
    bh: usize,
    /// Top-border label, truncated to fit.
    label: &'a str,
    /// Body lines; blank for missing rows.
    body: &'a [String],
    /// Text on the bottom border, truncated to `footer_room`.
    footer: &'a str,
}

/// Columns for the footer of an overlay `bw` columns wide: leave a corner and a
/// dash at each end. With no space between the dashes, omit the footer.
fn footer_room(bw: usize) -> usize {
    bw.saturating_sub(4)
}

/// Paint a centered overlay, then overwrite the bottom border with its footer.
fn render_overlay(out: &mut impl Write, app: &App, o: &Overlay) -> io::Result<()> {
    // Saturate coordinates at the origin for a box larger than the terminal.
    let x0 = (app.cols as usize).saturating_sub(o.bw) / 2;
    let y0 = (app.rows as usize).saturating_sub(o.bh) / 2;
    let (inner_w, inner_h) = (o.bw.saturating_sub(2), o.bh.saturating_sub(2));
    queue!(
        out,
        MoveTo(x0 as u16, y0 as u16),
        Print(format!("┌{}┐", top_border(o.label, inner_w)))
    )?;
    for k in 0..inner_h {
        let line = o.body.get(k).map_or("", String::as_str);
        queue!(
            out,
            MoveTo(x0 as u16, (y0 + 1 + k) as u16),
            Print(format!("│{}│", pad(line, inner_w)))
        )?;
    }
    let by = (y0 + 1 + inner_h) as u16;
    queue!(
        out,
        MoveTo(x0 as u16, by),
        Print(format!("└{}┘", "─".repeat(inner_w)))
    )?;
    queue!(
        out,
        MoveTo((x0 + 2) as u16, by),
        SetAttribute(Attribute::Dim),
        Print(truncate(o.footer, footer_room(o.bw))),
        SetAttribute(Attribute::Reset)
    )
}

fn render_peek(out: &mut impl Write, app: &App) -> io::Result<()> {
    let Some(i) = app.selected_task() else {
        return Ok(());
    };
    let v = &app.views[i];
    let cols = app.cols as usize;
    let rows = app.rows as usize;

    let bw = (cols * 3 / 4).clamp(24, cols.max(24));
    let bh = rows.saturating_sub(6).clamp(5, 16);

    // Use an empty body until the selected task's screen arrives.
    let (lines, alt_screen): (&[String], bool) = app
        .screen_for(v.id)
        .map_or((&[], false), |s| (&s.lines, s.alt_screen));
    let tail = peek_window(lines, bh.saturating_sub(2), alt_screen);

    let armed = matches!(app.mode, Mode::Jump { .. });
    let footer = peek_footer(armed, v, footer_room(bw));
    render_overlay(
        out,
        app,
        &Overlay {
            bw,
            bh,
            label: display_label(v),
            body: tail,
            footer: &footer,
        },
    )
}

/// Elements of the peek footer, in display order.
#[derive(Clone, Copy, PartialEq)]
enum PeekPart {
    Close,
    Attach,
    Upgrade,
    Preview,
}

/// Build the peek footer within `room` columns, with a blank one at each end: the
/// keys, the optional upgrade notice, and the preview source with any in-process
/// matcher. While a jump is `armed`, show its controls in place of the keys:
/// Space and Enter cancel it.
fn peek_footer(armed: bool, v: &TaskView, room: usize) -> String {
    use PeekPart::{Attach, Close, Preview, Upgrade};
    let (close, attach) = if armed {
        (JUMP_HINT, None)
    } else {
        ("space/esc close", Some("enter attach".to_string()))
    };
    let elements = [
        (Close, vec![close.to_string()]),
        (Attach, Vec::from_iter(attach)),
        (Upgrade, Vec::from_iter(v.upgrade.clone())),
        (
            Preview,
            vec![format!("preview: {}", preview_provenance(&v.preview))],
        ),
    ]
    .map(|(key, forms)| Element {
        key,
        sep: DOT,
        forms,
    });
    // The preview source goes first: it helps to diagnose a preview, not to act.
    let end = room.min(1);
    let shed = [Preview, Attach, Upgrade];
    let mut footer = fit_line(elements.into(), &shed, None, 1, room - end);
    footer.push_str(&" ".repeat(end));
    footer
}

/// Return at most `height` lines from the bottom of the peek window. On the
/// alternate screen, include the whole grid: preserve blank rows after partial
/// repaints to avoid shifting the view. On the primary screen, end at the last
/// non-blank row to omit grid padding and show short output from its first row.
fn peek_window(lines: &[String], height: usize, alt_screen: bool) -> &[String] {
    // `contents()` trims trailing padding, so a blank row is exactly empty.
    let end = if alt_screen {
        lines.len()
    } else {
        lines
            .iter()
            .rposition(|l| !l.is_empty())
            .map_or(0, |i| i + 1)
    };
    &lines[end.saturating_sub(height)..end]
}

/// The peek footer's provenance label: source, then the matcher rule when
/// one produced it, then the frozen flag. Examples: `title`, `floor (frozen)`.
fn preview_provenance(p: &Preview) -> String {
    let mut s = p.source.label().to_string();
    if let Some(rule) = p.rule {
        s.push('/');
        s.push_str(rule);
    }
    if p.frozen {
        s.push_str(" (frozen)");
    }
    s
}

/// One guide entry. In the grouped layout, use a common heading for adjacent
/// entries with the same `group`. For a legend entry, store the row glyph in `key`.
struct GuideEntry {
    key: &'static str,
    desc: &'static str,
    group: &'static str,
}

impl GuideEntry {
    const fn new(key: &'static str, desc: &'static str, group: &'static str) -> Self {
        Self { key, desc, group }
    }
}

/// Group label of the guide's glyph legend.
const LEGEND_GROUP: &str = "Glyphs";

/// List bindings first and keep all `LEGEND_GROUP` entries last so we can take
/// a prefix slice for `guide_keys`.
/// Place the first half of each group in the left column and the second half
/// in the right. Use the same glyph meanings as in the "Status glyphs" table in
/// `docs/commands.md`.
const GUIDE: &[GuideEntry] = &[
    GuideEntry::new("↑↓ / kj", "move selection", "Navigate"),
    GuideEntry::new("Tab ⇧Tab", "jump section", "Navigate"),
    GuideEntry::new("/", "find a task", "Navigate"),
    GuideEntry::new("M", "next tagged", "Navigate"),
    GuideEntry::new("'", "jump to tagged", "Navigate"),
    GuideEntry::new("enter", "attach", "Act"),
    GuideEntry::new("space", "peek", "Act"),
    GuideEntry::new("r", "rerun finished", "Act"),
    GuideEntry::new("U", "upgrade agent", "Act"),
    GuideEntry::new("X", "kill or remove", "Act"),
    GuideEntry::new("m", "tag in use", "Organize"),
    GuideEntry::new("]", "flagship", "Organize"),
    GuideEntry::new("g", "assign group", "Organize"),
    GuideEntry::new("R", "rename", "Organize"),
    GuideEntry::new("s", "cycle grouping", "Organize"),
    GuideEntry::new("n", "run here", "Create"),
    GuideEntry::new("@", "run in a dir", "Create"),
    GuideEntry::new("w", "save session", "Session"),
    GuideEntry::new("o", "load session", "Session"),
    GuideEntry::new("q", "detach", "Leave"),
    GuideEntry::new("Q", "quit and kill", "Leave"),
    GuideEntry::new("Ctrl-\\", "background", "Attached"),
    GuideEntry::new("Ctrl-]", "flagship / back", "Attached"),
    GuideEntry::new("●", "working", LEGEND_GROUP),
    GuideEntry::new("✻", "running", LEGEND_GROUP),
    GuideEntry::new("∙", "idle", LEGEND_GROUP),
    GuideEntry::new("✓", "exit 0", LEGEND_GROUP),
    GuideEntry::new("✗", "failed", LEGEND_GROUP),
    GuideEntry::new("◆", "in use", LEGEND_GROUP),
    GuideEntry::new("⚑", "flagship", LEGEND_GROUP),
    GuideEntry::new("↑", "upgradable", LEGEND_GROUP),
];

/// Return the bindings before the glyph legend in `GUIDE`.
fn guide_keys() -> &'static [GuideEntry] {
    let n = GUIDE
        .iter()
        .position(|e| e.group == LEGEND_GROUP)
        .unwrap_or(GUIDE.len());
    &GUIDE[..n]
}

/// Label `q` as quit in foreground mode: in-process tasks are stopped on exit.
fn guide_desc(e: &GuideEntry, daemon_backed: bool) -> &'static str {
    match e.key {
        "q" if !daemon_backed => "quit",
        _ => e.desc,
    }
}

/// Split `entries` into its contiguous group runs.
fn guide_groups(entries: &[GuideEntry]) -> Vec<&[GuideEntry]> {
    let mut groups = Vec::new();
    let mut start = 0;
    for i in 1..=entries.len() {
        if i == entries.len() || entries[i].group != entries[start].group {
            groups.push(&entries[start..i]);
            start = i;
        }
    }
    groups
}

/// Rows required for `entries` with group headings.
fn grouped_rows(entries: &[GuideEntry]) -> usize {
    guide_groups(entries)
        .iter()
        .map(|g| 1 + g.len().div_ceil(2))
        .sum()
}

/// Rows required for `entries` in two columns without headings.
fn flat_rows(entries: &[GuideEntry]) -> usize {
    entries.len().div_ceil(2)
}

/// Calculate how many body rows to use on a `rows`-tall terminal. When possible,
/// leave four rows for dashboard context and keep at least three for the guide
/// itself, allowing for both borders and one entry.
fn guide_body_height(rows: usize) -> usize {
    rows.saturating_sub(4).max(3) - 2
}

/// Lay out the guide in `body_h` rows and return the number of bindings omitted.
/// Try the full guide with headings, then without. If it still needs more room,
/// omit the entire legend and try again with headings, then without. Clip bindings
/// from the end only if the last attempt still needs more room.
fn guide_body(body_h: usize, daemon_backed: bool) -> (Vec<String>, usize) {
    // Measure the whole table with stored descriptions to keep the columns stable
    // when we omit the legend or use the shorter foreground label for `q`.
    let key_w = GUIDE.iter().map(|e| e.key.width()).max().unwrap_or(0);
    let desc_w = GUIDE.iter().map(|e| e.desc.width()).max().unwrap_or(0);
    let cell_w = key_w + 2 + desc_w;
    let cell = |e: &GuideEntry| format!("{}  {}", pad(e.key, key_w), guide_desc(e, daemon_backed));
    // Use a fixed left-cell width to align the right column across groups.
    let two_col = |run: &[GuideEntry]| -> Vec<String> {
        let h = run.len().div_ceil(2);
        (0..h)
            .map(|i| match run.get(h + i) {
                Some(r) => format!("  {}  {}", pad(&cell(&run[i]), cell_w), cell(r)),
                None => format!("  {}", cell(&run[i])),
            })
            .collect()
    };
    // Include headings when there is room for them. Otherwise try flat columns.
    let layout = |entries: &[GuideEntry]| -> Option<Vec<String>> {
        if grouped_rows(entries) <= body_h {
            let body = guide_groups(entries)
                .into_iter()
                .flat_map(|g| {
                    let header = std::iter::once(format!("  {}", g[0].group));
                    header.chain(two_col(g).into_iter().map(|r| format!("  {r}")))
                })
                .collect();
            Some(body)
        } else if flat_rows(entries) <= body_h {
            Some(two_col(entries))
        } else {
            None
        }
    };

    let keys = guide_keys();
    if let Some(body) = layout(GUIDE).or_else(|| layout(keys)) {
        return (body, 0);
    }
    let shown = (body_h * 2).min(keys.len());
    (two_col(&keys[..shown]), keys.len() - shown)
}

/// Render the centered guide with the key reference above the glyph legend.
fn render_guide(out: &mut impl Write, app: &App) -> io::Result<()> {
    let cols = app.cols as usize;
    let body_h = guide_body_height(app.rows as usize);
    let (body, hidden) = guide_body(body_h, app.daemon_backed);

    // Add two borders and one trailing padding column. Reserve at least four columns
    // for a valid border; clip rows at narrow widths instead of reflowing.
    let content_w = body.iter().map(|s| s.width()).max().unwrap_or(0);
    let bw = (content_w + 3).min(cols.max(4));
    let bh = body.len() + 2;

    // Report omitted entries on the bottom border.
    let more = if hidden > 0 {
        format!(" · +{hidden} more")
    } else {
        String::new()
    };
    render_overlay(
        out,
        app,
        &Overlay {
            bw,
            bh,
            label: "guide",
            body: &body,
            footer: &format!(" ? esc close{more} "),
        },
    )
}

/// The varying content of a bottom-panel picker; rendered within the shared skeleton in
/// `render_panel`.
struct Panel<'a> {
    /// Header line, painted by `highlight` as the focused field. With `input`,
    /// the prompt prefix the buffer is appended to.
    header: &'a str,
    /// Preformatted row labels; indented and marked with `▸` in the skeleton.
    labels: &'a [String],
    /// Index of the highlighted row.
    sel: usize,
    /// Row cap before the list scrolls.
    max_rows: usize,
    /// Footer hint; followed by the `x/y` position when clipped.
    hint: String,
    /// Dim placeholder shown instead of rows when `labels` is empty.
    empty: Option<&'a str>,
    /// Edit buffer rendered after `header` with the caret shown at its
    /// position; `None` paints the header verbatim with the cursor hidden.
    input: Option<&'a EditBuffer>,
}

/// Bottom-panel skeleton shared by the `@`, `g`, `/`, session, and Agent
/// panels, anchored to the bottom of the screen with the hint on the footer
/// row, and sized so the selected row stays visible.
fn render_panel(out: &mut impl Write, app: &App, p: &Panel) -> io::Result<()> {
    let cols = app.cols as usize;
    let rows = app.rows;
    let total = p.labels.len();

    let max_list = p.max_rows.min((rows as usize).saturating_sub(4)).max(1);
    // Keep the selected row visible.
    let (start, visible) = scroll_window(p.sel, total, max_list);
    let body = visible.max(1);
    let panel_h = (body + 2) as u16;
    let top = rows.saturating_sub(panel_h).max(2);

    let (header, cursor) = match p.input {
        Some(buf) => {
            let (line, cx) = caret_line(p.header, buf, cols);
            (Cow::Owned(line), Some(cx))
        }
        None => (Cow::Borrowed(p.header), None),
    };
    highlight(out, top, &header, cols, app.terminal_focused)?;

    if total == 0 {
        if let Some(msg) = p.empty {
            dim(out, top + 1, msg, cols)?;
        }
    } else {
        for row in 0..visible {
            let idx = start + row;
            let y = top + 1 + row as u16;
            let marker = if idx == p.sel { "▸ " } else { "  " };
            let line = format!("    {marker}{}", p.labels[idx]);
            if idx == p.sel {
                highlight(out, y, &line, cols, app.terminal_focused)?;
            } else {
                put(out, y, &line, cols)?;
            }
        }
    }

    let pos = if total > visible {
        format!(" · {}/{}", p.sel + 1, total)
    } else {
        String::new()
    };
    dim(
        out,
        top + 1 + body as u16,
        &format!("  {}{pos}", p.hint),
        cols,
    )?;

    match cursor {
        Some(cx) => queue!(out, MoveTo(cx, top), Show),
        None => queue!(out, Hide),
    }
}

/// The `@` picker: a bottom panel over the dashboard. A typed-path input plus the matching
/// subdirectories, `dir_sel` highlighted. The resolved path is row 0, so the list is never empty.
fn render_pickdir(out: &mut impl Write, app: &App) -> io::Result<()> {
    let labels: Vec<String> = app
        .dir_candidates
        .iter()
        .map(|c| {
            // Don't double the slash if the label is already a rooted path.
            let sep = if c.label.ends_with('/') { "" } else { "/" };
            format!("{}{sep}", c.label)
        })
        .collect();
    // Describe the action on Enter for the highlighted row.
    let action = match app.dir_candidates.get(app.dir_sel).map(|c| c.kind) {
        Some(DirKind::Use) => "enter run here",
        Some(DirKind::Jump) => "enter run here · tab browse",
        Some(DirKind::Into) => "enter/tab open",
        None => "",
    };
    render_panel(
        out,
        app,
        &Panel {
            header: "  @ ",
            labels: &labels,
            sel: app.dir_sel,
            max_rows: 8,
            hint: format!("{action} · ↑↓ pick · esc"),
            empty: None,
            input: Some(&app.dir_input),
        },
    )
}

/// The `g` picker: a bottom panel with the typed name and matching groups, `group_sel`
/// highlighted. Unassigned is always present at row 0, so the list cannot be empty.
fn render_pickgroup(out: &mut impl Write, app: &App) -> io::Result<()> {
    let labels: Vec<String> = app
        .group_candidates
        .iter()
        .map(|c| c.label.clone())
        .collect();
    // Mirror Enter: create unmatched text or act on the highlighted row.
    let action = if app.group_is_new() {
        "enter create"
    } else {
        match app.group_candidates.get(app.group_sel) {
            Some(c) if c.group.is_some() => "enter assign",
            Some(_) => "enter clear",
            None => "",
        }
    };
    render_panel(
        out,
        app,
        &Panel {
            header: "  g ",
            labels: &labels,
            sel: app.group_sel,
            max_rows: 8,
            hint: format!("{action} · ↑↓ pick · esc"),
            empty: None,
            input: Some(&app.group_input),
        },
    )
}

/// Render the `/` palette with matching tasks in dashboard order.
fn render_find(out: &mut impl Write, app: &App) -> io::Result<()> {
    let sections = app.sections();
    let section_of = |id: u64| -> &str {
        sections
            .iter()
            .find(|(_, idxs)| idxs.iter().any(|&i| app.views[i].id == id))
            .map_or("", |(label, _)| label.as_str())
    };
    let labels: Vec<String> = app
        .find_candidates
        .iter()
        .map(|&id| match app.views.iter().find(|v| v.id == id) {
            Some(v) => format!(
                "{} {} · {}",
                status_glyph(v),
                display_label(v),
                section_of(id)
            ),
            // Preserve row alignment if a snapshot removed this task.
            None => String::new(),
        })
        .collect();
    render_panel(
        out,
        app,
        &Panel {
            header: "  / ",
            labels: &labels,
            sel: app.find_sel,
            max_rows: 8,
            hint: "enter jump · ↑↓ pick · esc".to_string(),
            empty: Some("    (no matching tasks)"),
            input: Some(&app.find_input),
        },
    )
}

/// Build the Agent-page placeholder for an empty result. List missing registered agents to
/// explain why an unavailable agent was not matched; `missing` is in registry order.
fn agent_empty_text(missing: &[&str]) -> String {
    if missing.is_empty() {
        "    (no installed agent matches)".to_string()
    } else {
        format!(
            "    (no installed agent matches · {} not found on this host)",
            missing.join(", ")
        )
    }
}

/// Render the Agent page in a bottom panel: the same `❯` destination prefix as on Command,
/// the filter field, and matching installed agents in registry order. Highlight
/// `agent_sel`.
fn render_agent_page(out: &mut impl Write, app: &App) -> io::Result<()> {
    let prefix = format!("{}agent: ", spawn_prefix(app));
    let empty = agent_empty_text(&app.missing_agents());
    render_panel(
        out,
        app,
        &Panel {
            header: &prefix,
            labels: &app.agent_candidates,
            sel: app.agent_sel,
            max_rows: 8,
            hint: "↑↓ pick · enter launch · tab command · esc".to_string(),
            empty: Some(&empty),
            input: Some(&app.agent_input),
        },
    )
}

/// Format a recovery row with its variable-length label last for clipping.
fn recovery_row(e: &RecoveryEntry) -> String {
    let unit = if e.tasks == 1 { "task" } else { "tasks" };
    format!(
        "{} ago · {} {unit} · {}",
        rel_time(Duration::from_secs(e.age_secs)),
        e.tasks,
        e.label
    )
}

/// Render the saved-session or recovery page of the session picker.
fn render_session_picker(out: &mut impl Write, app: &App) -> io::Result<()> {
    // Preformat recovery rows for the recovery page.
    let recovery: Vec<String> = app.session_recovery.iter().map(recovery_row).collect();
    let (header, labels, sel, hint, empty) = match app.session_page {
        SessionPage::Saved => (
            "  load session",
            app.session_names.as_slice(),
            app.session_sel,
            tab_hint("↑↓ pick · enter load", "recovery", recovery.len()),
            Some("    (no saved sessions)"),
        ),
        SessionPage::Recovery => (
            "  recovery",
            recovery.as_slice(),
            app.recovery_sel,
            "↑↓ pick · enter load · tab saved · esc".to_string(),
            None,
        ),
    };
    render_panel(
        out,
        app,
        &Panel {
            header,
            labels,
            sel,
            max_rows: 10,
            hint,
            empty,
            input: None,
        },
    )
}

/// Indent `s` to center it in `width` columns. Clip and pad to the row with
/// `put` or `dim` at the call site.
fn center(s: &str, width: usize) -> String {
    format!("{}{s}", " ".repeat(width.saturating_sub(s.width()) / 2))
}

/// Full-screen reconnect prompt shown after a daemon connection drops.
fn render_disconnected(out: &mut impl Write, app: &App) -> io::Result<()> {
    let cols = app.cols as usize;
    let rows = app.rows;

    queue!(out, Hide)?;
    for y in 0..rows {
        put(out, y, "", cols)?;
    }

    // A `--foreground` core has no daemon: naming one on this screen would
    // contradict the mode, and there is no external process to reconnect to.
    let (title, hint) = if app.daemon_backed {
        ("⚠  daemon connection lost", "r  reconnect        q  quit")
    } else {
        ("⚠  core stopped", "q  quit")
    };
    let mid = rows / 2;
    put(out, mid.saturating_sub(1), &center(title, cols), cols)?;
    dim(out, mid + 1, &center(hint, cols), cols)?;
    Ok(())
}

fn render_attached(out: &mut impl Write, app: &App) -> io::Result<()> {
    let Some(i) = app.focused_task() else {
        return Ok(());
    };
    let v = &app.views[i];
    let screen = app.screen_for(v.id);

    queue!(out, Hide, MoveTo(0, 0))?;
    if let Some(s) = screen {
        // Clear the viewport for a stopped task: there are no formatted grid bytes
        // to overwrite the dashboard. Skip identical frames in `render` and wrap
        // each paint in DECSET 2026 to avoid repeated clears and tearing.
        if s.formatted.is_empty() {
            queue!(out, Clear(ClearType::All))?;
        }
        out.write_all(&s.formatted)?;
        // Repaint selected spans as reverse-video plain text over the child's
        // formatted output.
        for (row, col, text) in selection_overlay(app.selection(), &s.lines) {
            queue!(
                out,
                MoveTo(col, row),
                SetAttribute(Attribute::Reverse),
                Print(text),
                SetAttribute(Attribute::Reset)
            )?;
        }
    }

    let cols = app.cols as usize;
    let title = attached_title(v);
    let chord = chord_hint(app.chord_target(), &app.views, cols);
    let bar = attached_bar(
        &title,
        screen.map_or(0, |s| s.scrollback),
        app.notice(),
        chord,
        cols,
    );
    highlight(
        out,
        app.rows.saturating_sub(1),
        &bar,
        cols,
        app.terminal_focused,
    )?;

    // Place the real cursor where the child's is, so typing feels native.
    match screen {
        Some(s) if !s.hide_cursor => queue!(out, MoveTo(s.cursor.1, s.cursor.0), Show)?,
        _ => queue!(out, Hide)?,
    }
    Ok(())
}

/// Return one `(row, start_col, text)` overlay for each nonempty selected row.
fn selection_overlay<'a>(sel: Option<&Selection>, lines: &'a [String]) -> Vec<(u16, u16, &'a str)> {
    let (Some(sel), Some(last)) = (sel, lines.len().checked_sub(1)) else {
        return Vec::new();
    };
    lines
        .iter()
        .enumerate()
        .filter_map(|(row, text)| {
            sel.row_segment(row, text, last).map(|(col, seg)| {
                // Screen row counts are bounded by the terminal's `u16` height.
                (row as u16, col, seg)
            })
        })
        .collect()
}

/// Build the forms of the attached bar's `Ctrl-]` hint, longest first. Return
/// none without a destination. For a task destination, use `display_label` and
/// the dashboard title budget to match the label and truncation in its row.
fn chord_hint(chord: Option<Target>, views: &[TaskView], cols: usize) -> Vec<String> {
    let label = match chord {
        None => return Vec::new(),
        Some(Target::Flagship(_)) => return vec!["Ctrl-] flagship".to_string()],
        Some(Target::Dashboard) => "dashboard".to_string(),
        // For a `Task` destination from `chord_target`, the id is present in `views`.
        Some(Target::Task(id)) => match views.iter().find(|v| v.id == id) {
            Some(v) => truncate(display_label(v), title_width(cols)),
            None => return Vec::new(),
        },
    };
    vec![format!("Ctrl-] back to {label}"), "Ctrl-] back".to_string()]
}

/// Elements of the attached and scrollback bars, in display order.
#[derive(Clone, Copy, PartialEq)]
enum AttachedPart {
    Tag,
    Title,
    Live,
    Move,
    Background,
    Chord,
    Notice,
}

/// Build the attached or scrollback bar within `cols` columns. Shorten the title
/// first, then drop whole elements in the order below. Pass the forms of the
/// `Ctrl-]` hint in `chord`.
///
/// Draw a notice after the hints: with room for both, nothing moves when it
/// appears or expires. Drop everything else before cutting it, because it is up
/// for only a few seconds.
fn attached_bar(
    title: &str,
    scrollback: usize,
    notice: Option<&str>,
    chord: Vec<String>,
    cols: usize,
) -> String {
    use AttachedPart::{Background, Chord, Live, Move, Notice, Tag, Title};
    const GAP: &str = "    ";
    let scrolled = scrollback > 0;
    let tag = if scrolled {
        format!("[scroll ↑{scrollback}]")
    } else {
        "[attached]".to_string()
    };
    let in_scrollback = |hint: &str| scrolled.then(|| hint.to_string()).into_iter().collect();
    let elements = [
        (Tag, "", vec![tag]),
        (Title, " ", vec![title.to_string()]),
        (Live, GAP, in_scrollback("Esc live")),
        (Move, DOT, in_scrollback("PgUp/PgDn move")),
        (
            Background,
            if scrolled { DOT } else { GAP },
            vec!["Ctrl-\\ background".to_string()],
        ),
        (Chord, DOT, chord),
        (
            Notice,
            GAP,
            notice.map(str::to_string).into_iter().collect(),
        ),
    ]
    .map(|(key, sep, forms)| Element { key, sep, forms });
    // Name `Chord` twice: once for its short form, once to drop it.
    let shed: &[AttachedPart] = match (notice, scrolled) {
        (Some(_), _) => &[Chord, Chord, Move, Background, Live, Title, Tag],
        // Usual ways out such as `Ctrl-C` go to the task. Name the one that
        // works for as long as it fits.
        (None, false) => &[Chord, Chord, Title, Background],
        // Leaving scrollback is the usual next step, so `Live` goes last.
        (None, true) => &[Chord, Chord, Move, Title, Background, Live],
    };
    fit_line(elements.into(), shed, Some(Title), MARGIN, cols)
}

/// Visible `(start, count)` window that includes the selected list item.
pub fn scroll_window(sel: usize, total: usize, max: usize) -> (usize, usize) {
    if total == 0 || max == 0 {
        return (0, 0);
    }
    let count = total.min(max);
    let start = if sel >= count { sel + 1 - count } else { 0 };
    (start, count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{emulator::Emulator, testutil::rows};

    #[test]
    fn selection_overlay_spans_rows_and_rounds_wide_glyphs() {
        let lines = rows(&["a日本b", "  mid ", "tail"]);
        // A boundary inside 日 expands to the glyph's first cell; the middle
        // row starts at column 0 and excludes trailing whitespace.
        let mut sel = Selection::begin(0, 2);
        sel.extend(2, 1);
        assert_eq!(
            selection_overlay(Some(&sel), &lines),
            vec![(0, 1, "日本b"), (1, 0, "  mid"), (2, 0, "ta")]
        );
        assert!(selection_overlay(None, &lines).is_empty());
        assert!(selection_overlay(Some(&sel), &[]).is_empty());
    }

    /// A pane-sized grid whose first rows carry `content`, the rest blank.
    fn grid(content: &[&str], height: usize) -> Vec<String> {
        let mut g = rows(content);
        g.resize(height, String::new());
        g
    }

    #[test]
    fn peek_window_shows_short_output_from_its_first_row() {
        // Three rows in a 39-row grid: the window is those rows, not the
        // grid's blank tail.
        let g = grid(&["alpha", "beta", "gamma"], 39);
        assert_eq!(peek_window(&g, 14, false), &g[..3]);
    }

    #[test]
    fn peek_window_ends_at_the_last_non_blank_row() {
        // Twenty content rows, height 14: rows 6..20, trailing blanks skipped.
        let content: Vec<String> = (0..20).map(|i| format!("row{i}")).collect();
        let mut g = content.clone();
        g.resize(39, String::new());
        assert_eq!(peek_window(&g, 14, false), &content[6..20]);
    }

    #[test]
    fn peek_window_on_a_full_grid_is_the_bottom_slice() {
        // With a non-blank last row, crop at the grid bottom, preserving the
        // scrolled-output window.
        let g: Vec<String> = (0..39).map(|i| format!("row{i}")).collect();
        assert_eq!(peek_window(&g, 14, false), &g[25..]);
    }

    #[test]
    fn peek_window_keeps_interior_blank_rows() {
        let g = grid(&["para one", "", "para two"], 39);
        assert_eq!(peek_window(&g, 14, false), &g[..3]);
        // A window shorter than the content still ends at the last row.
        assert_eq!(peek_window(&g, 2, false), &g[1..3]);
    }

    #[test]
    fn peek_window_of_a_blank_grid_is_empty() {
        let g = grid(&[], 39);
        assert!(peek_window(&g, 14, false).is_empty());
        assert!(peek_window(&[], 14, false).is_empty());
        assert!(peek_window(&[], 14, true).is_empty());
    }

    #[test]
    fn peek_window_pins_the_alternate_screen_to_the_grid_bottom() {
        // Keep the bottom crop on a canvas with a blank tail: do not shift the window
        // after a partial repaint.
        let g = grid(&["dialog"], 39);
        assert_eq!(peek_window(&g, 14, true), &g[25..]);
        assert!(peek_window(&g, 14, true).iter().all(String::is_empty));
        // Height beyond the grid saturates to the whole grid.
        assert_eq!(peek_window(&g, 50, true), &g[..]);
        assert_eq!(peek_window(&g, 50, false), &g[..1]);
    }

    #[test]
    fn scroll_window_keeps_selection_visible() {
        assert_eq!(scroll_window(0, 5, 8), (0, 5)); // fits, no scroll
        assert_eq!(scroll_window(4, 5, 8), (0, 5));
        assert_eq!(scroll_window(7, 20, 8), (0, 8)); // last row of first window
        assert_eq!(scroll_window(8, 20, 8), (1, 8)); // scrolls one
        assert_eq!(scroll_window(19, 20, 8), (12, 8)); // last item
        for sel in 0..20 {
            let (start, count) = scroll_window(sel, 20, 8);
            assert!(sel >= start && sel < start + count, "sel {sel} off-window");
        }
    }

    /// Build recovery metadata for row-formatting tests.
    fn recovery_entry(age_secs: u64, tasks: u32, label: &str) -> RecoveryEntry {
        RecoveryEntry {
            stem: "20260101-000000-1".into(),
            label: label.into(),
            tasks,
            age_secs,
        }
    }

    /// Format recovery rows with age, task count, and label.
    #[test]
    fn recovery_row_shapes() {
        assert_eq!(
            recovery_row(&recovery_entry(3, 1, "autosaved 2026-01-01 00:00")),
            "3s ago · 1 task · autosaved 2026-01-01 00:00"
        );
        assert_eq!(
            recovery_row(&recovery_entry(240, 12, "autosaved 2026-01-02 08:30")),
            "4m ago · 12 tasks · autosaved 2026-01-02 08:30"
        );
        assert_eq!(
            recovery_row(&recovery_entry(2 * 86_400, 0, "x")),
            "2d ago · 0 tasks · x"
        );
    }

    /// Clip wide labels to the panel's exact column width.
    #[test]
    fn recovery_row_clips_column_exact_for_wide_labels() {
        let long = "日本語のラベルがここに延々と続いています";
        let row = recovery_row(&recovery_entry(90, 3, long));
        assert!(row.starts_with("1m ago · 3 tasks · "));
        for cols in [24usize, 40, 80] {
            let clipped = pad(&row, cols);
            assert_eq!(clipped.width(), cols, "cols {cols}: {clipped:?}");
        }
    }

    /// Add the sibling page's name to the hint only when it has entries.
    #[test]
    fn tab_hint_shows_the_count_only_when_nonzero() {
        assert_eq!(
            tab_hint("↑↓ pick · enter load", "recovery", 0),
            "↑↓ pick · enter load · esc"
        );
        assert_eq!(
            tab_hint("↑↓ pick · enter load", "recovery", 3),
            "↑↓ pick · enter load · tab recovery (3) · esc"
        );
    }

    /// Directory and group destinations appear only when present.
    #[test]
    fn spawn_prompt_decoration_shapes() {
        assert_eq!(prompt_line(None, None), "  ❯ ");
        assert_eq!(prompt_line(Some("~/x"), None), "  ❯ ~/x ▸ ");
        assert_eq!(prompt_line(None, Some("alpha")), "  ❯ alpha ▸ ");
        assert_eq!(
            prompt_line(Some("~/x"), Some("alpha")),
            "  ❯ ~/x ▸ alpha ▸ "
        );
    }

    /// Minimal task snapshot for display-label tests.
    fn view(name: Option<&str>) -> TaskView {
        TaskView {
            id: 1,
            command: "cargo test".into(),
            cwd: std::path::PathBuf::from("/tmp"),
            tagged: false,
            flagship: false,
            managed: false,
            group: None,
            name: name.map(str::to_string),
            lifecycle: Lifecycle::Active,
            upgrade: None,
            preview: Preview::floor(String::new()),
            active_ago: Some(std::time::Duration::from_secs(5)),
            quiet_ago: None,
            finished_ago: None,
        }
    }

    /// `view()` with the time-column inputs set. Its stretch began 2 h ago, so
    /// the active age ("2h") cannot collide with another state's age.
    fn timed_view(
        lifecycle: Lifecycle,
        quiet_ago: Option<Duration>,
        finished_ago: Option<Duration>,
    ) -> TaskView {
        TaskView {
            lifecycle,
            quiet_ago,
            finished_ago,
            active_ago: Some(Duration::from_hours(2)),
            ..view(None)
        }
    }

    /// Each state reads its own timestamp. Set the other two as well: when the
    /// state's own is missing, the age is `None`, not one of theirs.
    #[test]
    fn row_age_reads_only_the_timestamp_of_the_state() {
        let active = Some(Duration::from_hours(2));
        let quiet = Some(Duration::from_mins(4));
        let exited = Some(Duration::from_secs(3));
        for (lifecycle, own) in [
            (Lifecycle::Active, active),
            (Lifecycle::Idle, quiet),
            (Lifecycle::Ok, exited),
            (Lifecycle::Failed, exited),
            (Lifecycle::Stopped, None),
        ] {
            let all = timed_view(lifecycle, quiet, exited);
            assert_eq!(row_age(&all), own, "{lifecycle:?}");
            let missing = TaskView {
                active_ago: active.filter(|_| lifecycle != Lifecycle::Active),
                quiet_ago: quiet.filter(|_| lifecycle != Lifecycle::Idle),
                finished_ago: exited.filter(|_| !lifecycle.finished()),
                ..all
            };
            assert_eq!(row_age(&missing), None, "{lifecycle:?} without its own");
        }
    }

    /// Draw the state's age at the right edge, and a blank cell when it is missing.
    #[test]
    fn task_row_time_column_follows_lifecycle() {
        let quiet = Some(Duration::from_mins(4)); // renders "4m"
        let exited = Some(Duration::from_secs(3)); // renders "3s"
        let cases = [
            (Lifecycle::Ok, None, exited, " 3s"),
            (Lifecycle::Failed, None, exited, " 3s"),
            (Lifecycle::Idle, quiet, None, " 4m"),
            (Lifecycle::Active, quiet, None, " 2h"),
            (Lifecycle::Idle, None, None, "  "), // missing quiet timestamp
            (Lifecycle::Ok, None, None, "  "),   // missing exit timestamp
            (Lifecycle::Failed, None, None, "  "),
        ];
        for (lifecycle, quiet_ago, finished_ago, want) in cases {
            for tagged in [false, true] {
                let mut v = timed_view(lifecycle, quiet_ago, finished_ago);
                v.tagged = tagged;
                let row = task_row(&v, None, 80);
                assert!(
                    row.ends_with(want),
                    "{lifecycle:?} wanted {want:?}: {row:?}"
                );
                let glyph = match lifecycle {
                    Lifecycle::Active => "✻",
                    Lifecycle::Idle => "∙",
                    Lifecycle::Ok => "✓",
                    Lifecycle::Failed => "✗",
                    Lifecycle::Stopped => " ",
                };
                // Skip the two-column mark gutter before checking the glyph.
                let body: String = row.chars().skip(2).collect();
                assert!(body.starts_with(&format!("{glyph} ")), "{row:?}");
            }
        }
    }

    /// Show `●` for a working agent while its task is active or idle. Without the flag,
    /// keep the lifecycle glyphs; show completion glyphs after the task exits.
    #[test]
    fn task_row_glyph_follows_the_working_flag() {
        let cases = [
            (Lifecycle::Active, true, "●"),
            (Lifecycle::Idle, true, "●"),
            (Lifecycle::Active, false, "✻"),
            (Lifecycle::Idle, false, "∙"),
            (Lifecycle::Ok, true, "✓"),
            (Lifecycle::Failed, true, "✗"),
        ];
        for (lifecycle, working, glyph) in cases {
            let mut v = timed_view(lifecycle, None, None);
            v.preview.working = working;
            let row = task_row(&v, None, 80);
            let body: String = row.chars().skip(2).collect();
            assert!(
                body.starts_with(&format!("{glyph} ")),
                "{lifecycle:?} working={working}: {row:?}"
            );
        }
    }

    /// Leave the glyph and age blank for a stopped row, even with the active age
    /// supplied by `timed_view`: no process has run under the row.
    #[test]
    fn stopped_row_has_a_blank_glyph_and_time_cell() {
        let v = timed_view(Lifecycle::Stopped, None, None);
        let (lead, _, time) = task_row_parts(&v, None, 80);
        let body: String = lead.chars().skip(2).collect();
        assert!(body.starts_with("  "), "{lead:?}");
        assert_eq!(time, " ", "the time cell is its separator alone");
        assert_eq!(task_row(&v, None, 80).width(), 80);
    }

    /// Title a dashboard row with the task's custom name when set.
    #[test]
    fn task_row_prefers_the_custom_name() {
        let row = task_row(&view(None), None, 80);
        assert!(row.contains("cargo test"), "row was {row:?}");

        let row = task_row(&view(Some("api server")), None, 80);
        assert!(row.contains("api server"), "row was {row:?}");
        assert!(
            !row.contains("cargo test"),
            "the name replaces the command: {row:?}"
        );
    }

    /// Rows remain column-exact with wide and combining glyphs.
    #[test]
    fn task_row_is_column_exact_for_wide_glyphs() {
        let titles = [
            "plain ascii title",
            "日本語のタスクタイトルです", // 13 wide chars: fills title_w exactly at 80 cols
            "🚀 emoji 🚀 title",
            "e\u{0301}e\u{0301} combining", // combining marks are zero-width
        ];
        let previews = [
            "build ok",
            "ビルド中の😀プレビュー出力がここに続いています",
            "",
        ];
        for cols in [40usize, 80] {
            for title in titles {
                for preview in previews {
                    for upgrade in [None, Some("upgrade available".to_string())] {
                        let mut v = timed_view(Lifecycle::Active, None, None);
                        v.name = Some(title.to_string());
                        v.preview = Preview::floor(preview.to_string());
                        let want = if upgrade.is_some() { " ↑ 2h" } else { " 2h" };
                        v.upgrade = upgrade;
                        let row = task_row(&v, None, cols);
                        assert_eq!(
                            row.width(),
                            cols,
                            "cols {cols} title {title:?} preview {preview:?}: {row:?}"
                        );
                        assert!(row.ends_with(want), "time cell lost: {row:?}");
                    }
                }
            }
        }
    }

    /// Collect the text after each cursor move, discarding styling and empty lines.
    fn painted_lines(frame: &[u8]) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        for seq in std::str::from_utf8(frame).unwrap().split("\x1b[").skip(1) {
            let end = seq.find(|c: char| c.is_ascii_alphabetic()).unwrap();
            let (command, text) = seq[end..].split_at(1);
            if command == "H" {
                lines.push(String::new());
            }
            if let Some(line) = lines.last_mut() {
                line.push_str(text);
            }
        }
        lines.retain(|l| !l.is_empty());
        lines
    }

    /// Use a leading warning emoji in a long title, preview, or both. After
    /// truncation, check the width and age in selected, plain, and marker rows.
    #[test]
    fn dashboard_rows_keep_the_age_beside_cut_emoji() {
        let sign = "\u{26A0}\u{FE0F}";
        let long_title = format!("{sign} deploy the staging cluster and wait");
        let long_preview = format!("{sign} 3 warnings {}", "while compiling ".repeat(8));
        let mut app = App::new_foreground(12, 80);
        app.selected_id = Some(1);
        for (title, preview) in [
            (long_title.as_str(), "ok"),
            ("deploy", long_preview.as_str()),
            (&long_title, &long_preview),
        ] {
            app.views = (1..=3)
                .map(|id| {
                    let mut v = timed_view(Lifecycle::Active, None, None);
                    v.id = id;
                    v.name = Some(title.to_string());
                    v.preview = Preview::floor(preview.to_string());
                    if id == 3 {
                        v.preview.source = PreviewSource::Marker;
                    }
                    v
                })
                .collect();
            app.last_frame.clear();
            let mut out = Vec::new();
            render(&mut out, &mut app).unwrap();
            let lines = painted_lines(&out);
            for line in &lines {
                assert_eq!(line.width(), 80, "{line:?}");
            }
            let ages = lines.iter().filter(|l| l.ends_with(" 2h")).count();
            assert_eq!(ages, 3, "an age was pushed out: {lines:#?}");
        }
    }

    /// Check every width from 1 to 40 columns with wide and narrow text.
    /// Keep the full age whenever we have room for all the cells.
    #[test]
    fn dim_preview_row_is_column_exact_at_narrow_widths() {
        let texts = [
            "\u{26A0}\u{FE0F}",                            // 2 columns, char sum 1
            "1\u{FE0F}\u{20E3}",                           // 2 columns, char sum 1
            "\u{231A}\u{FE0E}",                            // 1 column, char sum 2
            "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}", // 2 columns, char sum 6
            "日",
            "a",
        ]
        .map(|s| s.repeat(40));
        for cols in 1..=40usize {
            for title in &texts {
                for preview in &texts {
                    let mut v = timed_view(Lifecycle::Active, None, None);
                    v.name = Some(title.clone());
                    v.preview = Preview::floor(preview.clone());
                    let mut out = Vec::new();
                    dim_preview_row(&mut out, 0, &v, None, cols).unwrap();
                    let row = painted_lines(&out).concat();
                    assert_eq!(row.width(), cols, "cols {cols}: {row:?}");
                    // marks, glyph, three separators, and the two-column age
                    if cols >= title_width(cols) + 8 {
                        assert!(row.ends_with(" 2h"), "cols {cols}: {row:?}");
                    }
                }
            }
        }
    }

    /// Row-cell display widths depend on `cols`, not their contents.
    #[test]
    fn task_row_cells_hold_their_column_budgets() {
        let cols = 72;
        let ascii = timed_view(Lifecycle::Active, None, None);
        let mut wide = timed_view(Lifecycle::Active, None, None);
        wide.name = Some("日本語のテスト".into());
        wide.preview = Preview::floor("進捗 50% 😀".into());
        let (al, ap, at) = task_row_parts(&ascii, None, cols);
        let (wl, wp, wt) = task_row_parts(&wide, None, cols);
        assert_eq!(al.width(), wl.width(), "lead width varies with content");
        assert_eq!(ap.width(), wp.width(), "preview width varies with content");
        assert_eq!(at.width(), wt.width(), "time width varies with content");
        assert_eq!(wl.width() + wp.width() + wt.width(), cols);
    }

    /// Draw `↑ ` immediately before the age on an upgradable row. Take its two
    /// columns from the preview to preserve the age column, leading mark columns,
    /// and lead cell, including on a tagged flagship.
    #[test]
    fn task_row_upgrade_marker_precedes_the_age() {
        for cols in [40usize, 80] {
            let mut plain = timed_view(Lifecycle::Idle, Some(Duration::from_mins(4)), None);
            plain.tagged = true;
            plain.flagship = true;
            plain.preview = Preview::floor("x".repeat(cols));
            let stale = TaskView {
                upgrade: Some("upgrade available".into()),
                ..plain.clone()
            };
            let (pl, pp, pt) = task_row_parts(&plain, None, cols);
            let (sl, sp, st) = task_row_parts(&stale, None, cols);
            assert_eq!(pt, " 4m");
            assert_eq!(st, " ↑ 4m");
            assert_eq!(sl, pl, "the lead cell, marks included, is unchanged");
            assert_eq!(sp.width() + 2, pp.width(), "the preview yields two columns");
            let row = task_row(&stale, None, cols);
            assert_eq!(row.width(), cols, "{row:?}");
            assert!(row.starts_with("◆⚑"), "{row:?}");
        }
    }

    /// Every entry is non-empty, no key is duplicated, and each group label is
    /// one contiguous run (the renderer prints a header per run).
    #[test]
    fn guide_table_is_unique_and_partitioned_by_group() {
        let mut keys: Vec<&str> = Vec::new();
        for e in GUIDE {
            assert!(!e.key.is_empty(), "empty key beside {:?}", e.desc);
            assert!(!e.desc.is_empty(), "empty description beside {}", e.key);
            assert!(!keys.contains(&e.key), "duplicate key {}", e.key);
            keys.push(e.key);
        }
        let groups = guide_groups(GUIDE);
        let mut labels: Vec<&str> = groups.iter().map(|g| g[0].group).collect();
        let total: usize = groups.iter().map(|g| g.len()).sum();
        assert_eq!(total, GUIDE.len(), "the runs must cover the table");
        labels.sort_unstable();
        let distinct = labels.len();
        labels.dedup();
        assert_eq!(labels.len(), distinct, "a group must be one contiguous run");
        // Keep the legend last so slicing before its first entry gets every binding.
        assert_eq!(groups.last().unwrap()[0].group, LEGEND_GROUP);
    }

    /// List glyphs in tally order, followed by the two row marks and the upgrade
    /// marker. Check that every nonblank row status glyph is tallied in the header.
    #[test]
    fn guide_legend_names_the_row_glyphs_in_tally_order() {
        let legend: Vec<&str> = GUIDE[guide_keys().len()..].iter().map(|e| e.key).collect();
        let mut want: Vec<&str> = TALLY_GLYPHS.to_vec();
        want.extend(["◆", "⚑", "↑"]);
        assert_eq!(legend, want);

        let lifecycles = [
            Lifecycle::Active,
            Lifecycle::Idle,
            Lifecycle::Ok,
            Lifecycle::Failed,
            Lifecycle::Stopped,
        ];
        for lifecycle in lifecycles {
            for working in [false, true] {
                let mut v = timed_view(lifecycle, None, None);
                v.preview.working = working;
                let glyph = status_glyph(&v);
                if lifecycle == Lifecycle::Stopped {
                    assert_eq!(glyph, " ");
                } else {
                    assert!(TALLY_GLYPHS.contains(&glyph), "{lifecycle:?}: {glyph:?}");
                }
            }
        }
    }

    /// Terminal height for exactly `body_h` guide body rows.
    fn rows_for(body_h: usize) -> usize {
        let rows = body_h + 6;
        assert_eq!(guide_body_height(rows), body_h);
        rows
    }

    /// As height decreases, omit headings, then the whole legend, then clip bindings
    /// from the end. Include only the clipped bindings in `+N more`.
    #[test]
    fn guide_drops_headings_then_the_legend_then_clips_keys() {
        let keys = guide_keys();
        let has_legend = |body: &[String]| body.iter().any(|l| l.contains("exit 0"));
        // Match the padded cell to distinguish the `]` binding from `Ctrl-]` and `⚑`,
        // which also use "flagship" in their descriptions.
        let key_w = GUIDE.iter().map(|e| e.key.width()).max().unwrap();
        let has_key = |body: &[String], e: &GuideEntry| {
            let cell = format!("{}  {}", pad(e.key, key_w), e.desc);
            body.iter().any(|l| l.contains(&cell))
        };
        // Choose a distinct height for each case below.
        assert!(grouped_rows(GUIDE) > flat_rows(GUIDE));
        assert!(flat_rows(GUIDE) > flat_rows(keys));

        // At full height, include group headings and the legend.
        let rows = rows_for(grouped_rows(GUIDE));
        let (body, hidden) = guide_body(guide_body_height(rows), true);
        assert_eq!(hidden, 0);
        assert!(body.iter().any(|l| l.trim() == LEGEND_GROUP), "{body:#?}");
        assert!(body.iter().any(|l| l.trim() == "Navigate"), "{body:#?}");
        assert!(has_legend(&body), "{body:#?}");

        // With fewer rows, keep all entries and omit headings.
        let rows = rows_for(flat_rows(GUIDE));
        let (body, hidden) = guide_body(guide_body_height(rows), true);
        assert_eq!(hidden, 0);
        assert_eq!(body.len(), flat_rows(GUIDE));
        assert!(!body.iter().any(|l| l.trim() == LEGEND_GROUP), "{body:#?}");
        assert!(has_legend(&body), "{body:#?}");

        // At the next height, drop the entire legend and keep every binding.
        let rows = rows_for(flat_rows(GUIDE) - 1);
        let (body, hidden) = guide_body(guide_body_height(rows), true);
        assert_eq!(hidden, 0);
        assert!(!has_legend(&body), "{body:#?}");
        assert!(!body.iter().any(|l| l.contains('●')), "{body:#?}");
        for e in keys {
            assert!(has_key(&body, e), "{} missing: {body:#?}", e.key);
        }

        // At the smallest height, clip bindings from the end and count them in `hidden`.
        let body_h = flat_rows(keys) - 1;
        let rows = rows_for(body_h);
        let (body, hidden) = guide_body(guide_body_height(rows), true);
        assert_eq!(body.len(), body_h);
        assert_eq!(hidden, keys.len() - 2 * body_h);
        assert!(!has_legend(&body), "{body:#?}");
        let (shown, clipped) = keys.split_at(keys.len() - hidden);
        assert!(shown.iter().all(|e| has_key(&body, e)), "{body:#?}");
        assert!(!clipped.iter().any(|e| has_key(&body, e)), "{body:#?}");
    }

    /// The header text for `views` in state grouping, on a wide terminal.
    fn header_line(views: &[TaskView]) -> String {
        let runs = header_runs(views, GroupMode::State, false, None, 200);
        runs.into_iter().map(|(text, _)| text).collect()
    }

    /// Use `status_glyph` to tally rows in glyph order. Omit empty tallies and
    /// print the stopped count last as `N stopped`.
    #[test]
    fn header_tallies_the_row_glyphs() {
        let row = |lifecycle, working| {
            let mut v = timed_view(lifecycle, None, None);
            v.preview.working = working;
            v
        };
        let tally = |views: &[TaskView]| -> String {
            let line = header_line(views);
            let line = line.strip_prefix("  fleetcom").unwrap();
            let tally = line.strip_suffix("      by state · dir · custom");
            tally.unwrap().to_string()
        };

        // Empty fleet: no tallies, one gap between the name and the strip.
        assert_eq!(tally(&[]), "");

        // A working agent in a quiet spell is `Idle` but drawn and counted `●`.
        let quiet_agent = row(Lifecycle::Idle, true);
        assert_eq!(status_glyph(&quiet_agent), "●");
        assert_eq!(tally(std::slice::from_ref(&quiet_agent)), "   ● 1");

        // Every bucket, out of order: glyph order, `✓` and `✗` apart.
        let all = [
            row(Lifecycle::Failed, false),
            row(Lifecycle::Ok, false),
            row(Lifecycle::Ok, false),
            row(Lifecycle::Idle, false),
            row(Lifecycle::Active, false),
            row(Lifecycle::Active, true),
            quiet_agent.clone(),
            row(Lifecycle::Stopped, false),
        ];
        assert_eq!(tally(&all), "   ● 2  ✻ 1  ∙ 1  ✓ 2  ✗ 1 · 1 stopped");

        // Zero buckets are omitted.
        let sparse = [row(Lifecycle::Failed, false), row(Lifecycle::Active, false)];
        assert_eq!(tally(&sparse), "   ✻ 1  ✗ 1");

        // Stopped alone, with no separator.
        let stopped = [
            row(Lifecycle::Stopped, false),
            row(Lifecycle::Stopped, false),
        ];
        assert_eq!(tally(&stopped), "   2 stopped");
    }

    /// Count upgradable rows as `↑ N` after the tallies and any stopped count,
    /// with three spaces before `↑` and the count before `by`. Omit it at zero
    /// and also count every upgradable row under its glyph.
    #[test]
    fn header_counts_upgradable_rows_apart() {
        let stale = |lifecycle, working| TaskView {
            upgrade: Some("upgrade available".into()),
            preview: Preview {
                working,
                ..Preview::floor(String::new())
            },
            ..timed_view(lifecycle, None, None)
        };
        let fresh = timed_view(Lifecycle::Active, None, None);

        assert_eq!(
            header_line(std::slice::from_ref(&fresh)),
            "  fleetcom   ✻ 1      by state · dir · custom",
            "no marker at zero"
        );
        assert_eq!(
            header_line(&[stale(Lifecycle::Idle, true), fresh.clone()]),
            "  fleetcom   ● 1  ✻ 1   ↑ 1      by state · dir · custom"
        );
        assert_eq!(
            header_line(&[
                stale(Lifecycle::Active, false),
                stale(Lifecycle::Idle, false),
                timed_view(Lifecycle::Failed, None, None),
                timed_view(Lifecycle::Stopped, None, None),
            ]),
            "  fleetcom   ✻ 1  ∙ 1  ✗ 1 · 1 stopped   ↑ 2      by state · dir · custom"
        );
    }

    /// Check `draw` at every width from 0 to 200. List the elements in `parts`
    /// in display order: the gap before each, then its forms, longest first.
    /// `last` is the index of the element that remains.
    /// - Stay within the width, and draw `whole` wherever it fits.
    /// - Draw every element in one of its forms, unless `last` is alone.
    /// - As the width grows, never lose an element or return to a shorter form.
    fn check_bar(
        whole: &str,
        parts: &[(&str, &[&str])],
        last: usize,
        draw: impl Fn(usize) -> String,
    ) {
        let mut before = vec![0; parts.len()];
        for cols in 0..=200 {
            let bar = draw(cols);
            let case = format!("cols {cols}: {bar:?}");
            assert!(bar.width() <= cols, "too wide at {case}");
            if cols >= whole.width() {
                assert_eq!(bar, whole, "cols {cols}");
            }
            // Rank each element: 0 when absent, higher for a longer form.
            let mut ranks = vec![0; parts.len()];
            let mut rest = bar.trim();
            for (rank, (gap, forms)) in ranks.iter_mut().zip(parts) {
                let first = rest.len() == bar.trim().len();
                let text = if first {
                    Some(rest)
                } else {
                    rest.strip_prefix(gap)
                };
                let found = text.and_then(|text| {
                    (1..=forms.len())
                        .rev()
                        .zip(*forms)
                        .find_map(|(rank, form)| Some((rank, text.strip_prefix(form)?)))
                });
                if let Some(found) = found {
                    (*rank, rest) = found;
                }
            }
            if ranks.iter().all(|rank| *rank == 0) {
                assert!(!rest.is_empty() || cols <= 2, "nothing left at {case}");
                let kept = rest.trim_end_matches('…');
                assert!(parts[last].1[0].starts_with(kept), "partial at {case}");
            } else {
                assert_eq!(rest, "", "partial at {case}");
                assert!(ranks[last] > 0, "wrong element left at {case}");
            }
            let kept = ranks.iter().zip(&before).all(|(now, before)| now >= before);
            assert!(kept, "element lost or shortened at {case}");
            before = ranks;
        }
    }

    /// The fleet from the design: 31 tasks under glyphs, 13 stopped, and one
    /// upgradable.
    fn mixed_fleet() -> Vec<TaskView> {
        let rows = [
            (2, Lifecycle::Idle, true),
            (2, Lifecycle::Active, false),
            (26, Lifecycle::Idle, false),
            (1, Lifecycle::Failed, false),
            (13, Lifecycle::Stopped, false),
        ];
        let mut views = Vec::new();
        for (count, lifecycle, working) in rows {
            for _ in 0..count {
                let mut v = timed_view(lifecycle, None, None);
                v.id = views.len() as u64 + 1;
                v.preview.working = working;
                views.push(v);
            }
        }
        views[0].upgrade = Some("upgrade available".into());
        views
    }

    /// `n` tasks in one state.
    fn uniform_fleet(n: usize, lifecycle: Lifecycle) -> Vec<TaskView> {
        vec![timed_view(lifecycle, None, None); n]
    }

    /// Drop header elements by priority at every width, for a mixed fleet, a
    /// fleet of stopped tasks and an empty one.
    #[test]
    fn header_gains_elements_and_never_loses_one_as_it_widens() {
        let position = |text: &str| (!text.is_empty()).then(|| text.to_string());
        for (active, short) in [
            (GroupMode::State, "by state"),
            (GroupMode::Dir, "by dir"),
            (GroupMode::Custom, "by custom"),
        ] {
            let strip: (&str, &[&str]) = ("      ", &["by state · dir · custom", short]);
            let draw = |views: &[TaskView], foreground, at: &str, cols| -> String {
                let runs = header_runs(views, active, foreground, position(at), cols);
                runs.into_iter().map(|(text, _)| text).collect()
            };

            let views = mixed_fleet();
            check_bar(
                "  fleetcom   ● 2  ✻ 2  ∙ 26  ✗ 1 · 13 stopped   ↑ 1      by state · dir · custom · foreground · 12/44",
                &[
                    ("", &["fleetcom"]),
                    ("   ", &["● 2  ✻ 2  ∙ 26  ✗ 1"]),
                    (" · ", &["13 stopped"]),
                    ("   ", &["↑ 1"]),
                    strip,
                    (" · ", &["foreground"]),
                    (" · ", &["12/44"]),
                ],
                1,
                |cols| draw(&views, true, "12/44", cols),
            );

            let views = uniform_fleet(13, Lifecycle::Stopped);
            check_bar(
                "  fleetcom   13 stopped      by state · dir · custom · 12/13",
                &[
                    ("", &["fleetcom"]),
                    ("   ", &["13 stopped"]),
                    strip,
                    (" · ", &["12/13"]),
                ],
                1,
                |cols| draw(&views, false, "12/13", cols),
            );

            check_bar(
                "  fleetcom      by state · dir · custom · foreground",
                &[("", &["fleetcom"]), strip, (" · ", &["foreground"])],
                0,
                |cols| draw(&[], true, "", cols),
            );
        }
    }

    /// Check the header at the widths where an element goes.
    #[test]
    fn header_drops_elements_by_priority() {
        let mixed = mixed_fleet();
        let stopped = uniform_fleet(13, Lifecycle::Stopped);
        let active = uniform_fleet(40, Lifecycle::Active);
        #[rustfmt::skip]
        let cases = [
            // Every element, in the order they go
            (&mixed[..], "12/44", 101, "  fleetcom   ● 2  ✻ 2  ∙ 26  ✗ 1 · 13 stopped   ↑ 1      by state · dir · custom · foreground · 12/44"),
            (&mixed, "12/44", 100, "  fleetcom   ● 2  ✻ 2  ∙ 26  ✗ 1 · 13 stopped   ↑ 1      by state · foreground · 12/44"),
            (&mixed, "12/44", 85, "  fleetcom   ● 2  ✻ 2  ∙ 26  ✗ 1   ↑ 1      by state · foreground · 12/44"),
            (&mixed, "12/44", 72, "  ● 2  ✻ 2  ∙ 26  ✗ 1   ↑ 1      by state · foreground · 12/44"),
            (&mixed, "12/44", 61, "  ● 2  ✻ 2  ∙ 26  ✗ 1      by state · foreground · 12/44"),
            (&mixed, "12/44", 55, "  ● 2  ✻ 2  ∙ 26  ✗ 1 · foreground · 12/44"),
            (&mixed, "12/44", 41, "  ● 2  ✻ 2  ∙ 26  ✗ 1 · foreground"),
            (&mixed, "12/44", 33, "  ● 2  ✻ 2  ∙ 26  ✗ 1"),
            (&mixed, "12/44", 20, "  ● 2  ✻ 2  ∙ 26  ✗…"),
            // Only stopped tasks: their count remains.
            (&stopped, "12/13", 58, "  fleetcom   13 stopped      by state · foreground · 12/13"),
            (&stopped, "12/13", 57, "  13 stopped      by state · foreground · 12/13"),
            (&stopped, "12/13", 46, "  13 stopped · foreground · 12/13"),
            (&stopped, "12/13", 32, "  13 stopped · foreground"),
            (&stopped, "12/13", 24, "  13 stopped"),
            (&stopped, "12/13", 11, "  13 stopp…"),
            // Nothing to count: the name remains.
            (&[], "", 52, "  fleetcom      by state · dir · custom · foreground"),
            (&[], "", 51, "  fleetcom      by state · foreground"),
            (&[], "", 36, "  fleetcom · foreground"),
            (&[], "", 22, "  fleetcom"),
            (&[], "", 9, "  fleetc…"),
            // A long list under `--foreground`
            (&active, "12/40", 66, "  fleetcom   ✻ 40      by state · foreground · 12/40"),
            (&active, "12/40", 51, "  ✻ 40      by state · foreground · 12/40"),
            (&active, "12/40", 40, "  ✻ 40 · foreground · 12/40"),
            (&active, "12/40", 26, "  ✻ 40 · foreground"),
            (&active, "12/40", 18, "  ✻ 40"),
        ];
        for (views, position, cols, want) in cases {
            let position = (!position.is_empty()).then(|| position.to_string());
            let runs = header_runs(views, GroupMode::State, true, position, cols);
            let line: String = runs.into_iter().map(|(text, _)| text).collect();
            assert_eq!(line, want, "cols {cols}");
        }
    }

    /// Draw the design's fleet at its widths and read the intensity of each cell:
    /// dim for the inactive modes and the dots of the strip, bold for the rest.
    #[test]
    fn drawn_header_keeps_the_active_mode_bold_at_every_width() {
        use alacritty_terminal::{index::Line, term::cell::Flags};

        let mut app = App::new_foreground(24, 88);
        app.daemon_backed = true;
        app.group_mode = GroupMode::Custom;
        app.views = mixed_fleet();
        let mut tasks = app.list_rows().into_iter().filter_map(|row| match row {
            Row::Task(i) => Some(app.views[i].id),
            Row::Section(_) => None,
        });
        app.selected_id = tasks.nth(11);

        let whole = "\x1b[1m  fleetcom   ● 2  ✻ 2  ∙ 26  ✗ 1 · 13 stopped   ↑ 1      by \x1b[0m\
            \x1b[2mstate\x1b[0m\x1b[2m · \x1b[0m\x1b[2mdir\x1b[0m\x1b[2m · \x1b[0m\
            \x1b[1mcustom\x1b[0m\x1b[1m · 12/44\x1b[0m";
        #[rustfmt::skip]
        let cases = [
            (120, "  fleetcom   ● 2  ✻ 2  ∙ 26  ✗ 1 · 13 stopped   ↑ 1      by custom · 12/44", "state · dir · "),
            (88, "  fleetcom   ● 2  ✻ 2  ∙ 26  ✗ 1 · 13 stopped   ↑ 1      by custom · 12/44", "state · dir · "),
            (80, "  fleetcom   ● 2  ✻ 2  ∙ 26  ✗ 1 · 13 stopped   ↑ 1      by custom · 12/44", ""),
            (60, "  ● 2  ✻ 2  ∙ 26  ✗ 1   ↑ 1      by custom · 12/44", ""),
        ];
        for (cols, want_bold, want_dim) in cases {
            app.cols = cols;
            app.last_frame.clear();
            let mut out = Vec::new();
            render(&mut out, &mut app).unwrap();
            if cols >= 88 {
                // The same bytes as when we cut the header from the right.
                let blank = " ".repeat(usize::from(cols) - 88);
                let row = format!("\x1b[1;1H{whole}{blank}\x1b[2;1H");
                let frame = String::from_utf8(out.clone()).unwrap();
                assert!(frame.contains(&row), "cols {cols}: {frame:?}");
            }
            let term = crate::testutil::parse_term(&out, 24, cols.into());
            let (mut bold, mut dim, mut plain) = (String::new(), String::new(), String::new());
            for cell in &term.grid()[Line(0)] {
                match cell.flags & (Flags::BOLD | Flags::DIM) {
                    Flags::BOLD => bold.push(cell.c),
                    Flags::DIM => dim.push(cell.c),
                    flags => {
                        assert!(flags.is_empty(), "cols {cols}: Bold and Dim stacked");
                        plain.push(cell.c);
                    }
                }
            }
            assert_eq!(bold, want_bold, "cols {cols}");
            assert_eq!(dim, want_dim, "cols {cols}");
            assert_eq!(plain.trim(), "", "cols {cols}");
        }

        // Call out the mode without a daemon.
        app.daemon_backed = false;
        app.cols = 120;
        app.last_frame.clear();
        let mut out = Vec::new();
        render(&mut out, &mut app).unwrap();
        let frame = String::from_utf8(out).unwrap();
        assert!(frame.contains("\x1b[1m · foreground · 12/44\x1b[0m"));
    }

    /// Insert the upgrade notice between the keys and `preview:`, in the plain and
    /// armed-jump footers alike; omit the segment without a notice.
    #[test]
    fn peek_footer_places_the_upgrade_notice_before_the_provenance() {
        let plain = timed_view(Lifecycle::Active, None, None);
        let stale = TaskView {
            upgrade: Some("upgrade available".into()),
            ..plain.clone()
        };
        assert_eq!(
            peek_footer(false, &plain, 80),
            " space/esc close · enter attach · preview: floor "
        );
        assert_eq!(
            peek_footer(false, &stale, 80),
            " space/esc close · enter attach · upgrade available · preview: floor "
        );
        assert_eq!(
            peek_footer(true, &stale, 80),
            format!(" {JUMP_HINT} · upgrade available · preview: floor ")
        );
    }

    /// An upgradable task whose preview has a long source.
    fn anchored_view() -> TaskView {
        TaskView {
            upgrade: Some("upgrade available".into()),
            preview: Preview {
                source: PreviewSource::Anchor,
                rule: Some("codex:approval-menu"),
                ..Preview::floor(String::new())
            },
            ..view(None)
        }
    }

    /// Drop the preview source first and the way out last.
    #[test]
    fn peek_footer_drops_elements_by_priority() {
        let v = anchored_view();
        #[rustfmt::skip]
        let cases = [
            (false, 90, " space/esc close · enter attach · upgrade available · preview: anchor/codex:approval-menu "),
            (false, 86, " space/esc close · enter attach · upgrade available "),
            (false, 56, " space/esc close · enter attach · upgrade available "),
            (false, 51, " space/esc close · upgrade available "),
            (false, 36, " space/esc close "),
            (false, 16, " space/esc clo… "),
            (true, 86, " 1–9, 0 jump · esc cancel · upgrade available · preview: anchor/codex:approval-menu "),
            (true, 56, " 1–9, 0 jump · esc cancel · upgrade available "),
            (true, 45, " 1–9, 0 jump · esc cancel "),
        ];
        for (armed, room, want) in cases {
            assert_eq!(peek_footer(armed, &v, room), want, "room {room}");
        }

        let upgrade: (&str, &[&str]) = (" · ", &["upgrade available"]);
        let preview: (&str, &[&str]) = (" · ", &["preview: anchor/codex:approval-menu"]);
        check_bar(
            cases[0].2,
            &[
                ("", &["space/esc close"]),
                (" · ", &["enter attach"]),
                upgrade,
                preview,
            ],
            0,
            |room| peek_footer(false, &v, room),
        );
        check_bar(
            cases[6].2,
            &[("", &["1–9, 0 jump · esc cancel"]), upgrade, preview],
            0,
            |room| peek_footer(true, &v, room),
        );
    }

    /// Overlay borders remain column-exact for wide and overlong labels.
    #[test]
    fn top_border_fills_to_inner_width() {
        for label in ["cargo test", "日本語のテスト", "🚀 build", "e\u{0301}", ""] {
            let b = top_border(label, 40);
            assert_eq!(b.width(), 40, "label {label:?}: {b:?}");
        }
        // Overlong labels truncate inside the border rather than widening it.
        let b = top_border(&"長".repeat(40), 40);
        assert_eq!(b.width(), 40, "{b:?}");
    }

    /// Render `o` on a blank screen `cols` columns wide. Return the bottom
    /// border starting at the left corner.
    fn overlay_bottom(o: &Overlay, cols: u16) -> String {
        const ROWS: u16 = 12;
        let app = App::new_foreground(ROWS, cols);
        let mut out = Vec::new();
        render_overlay(&mut out, &app, o).unwrap();
        let mut screen = Emulator::new(ROWS, cols, 0);
        screen.process(&out);
        let grid = screen.contents();
        let row = grid.lines().rfind(|l| !l.is_empty()).unwrap();
        row.trim_start().to_string()
    }

    /// Preserve both corners and the adjacent dashes even with a long footer.
    #[test]
    fn overlay_footer_stays_inside_the_border() {
        for bw in 3..=40usize {
            for footer in ["", " ? esc close ", &"f".repeat(bw), &"長".repeat(40)] {
                let o = Overlay {
                    bw,
                    bh: 5,
                    label: "guide",
                    body: &[],
                    footer,
                };
                let bottom = overlay_bottom(&o, 40);
                assert_eq!(bottom.width(), bw, "bw {bw} {footer:?}: {bottom:?}");
                assert!(bottom.starts_with("└─"), "bw {bw} {footer:?}: {bottom:?}");
                assert!(bottom.ends_with("─┘"), "bw {bw} {footer:?}: {bottom:?}");
            }
        }
    }

    /// Draw whole elements of the Peek footer inside the border, at every width
    /// that holds the box. A cut would mean that the footer was fitted to more
    /// room than the border leaves it.
    #[test]
    fn peek_footer_drops_whole_elements_before_the_corner() {
        let mut app = App::new_foreground(24, 80);
        app.mode = Mode::Peek;
        app.selected_id = Some(1);
        app.views = vec![anchored_view()];
        let mut bottom = |cols| {
            app.cols = cols;
            app.last_frame.clear();
            let mut out = Vec::new();
            render(&mut out, &mut app).unwrap();
            let mut screen = Emulator::new(24, cols, 0);
            screen.process(&out);
            let grid = screen.contents();
            let bottom = grid.lines().find(|l| l.contains('└')).unwrap();
            bottom.trim_start().to_string()
        };
        assert_eq!(
            bottom(80),
            "└─ space/esc close · enter attach · upgrade available ─────┘"
        );
        // The box is 94 columns wide and leaves 90, the width of the whole footer.
        assert_eq!(
            bottom(126),
            "└─ space/esc close · enter attach · upgrade available · preview: anchor/codex:approval-menu ─┘"
        );
        for cols in 24..=200 {
            let bottom = bottom(cols);
            assert!(!bottom.contains('…'), "cols {cols}: {bottom:?}");
            assert!(bottom.starts_with("└─ space/esc close "), "{bottom:?}");
            assert!(bottom.ends_with("─┘"), "{bottom:?}");
        }
    }

    /// Compose the peek footer's provenance label from source, rule, and frozen state.
    #[test]
    fn preview_provenance_label_shapes() {
        let mut p = Preview::floor(String::new());
        assert_eq!(preview_provenance(&p), "floor");
        p.source = PreviewSource::Title;
        p.frozen = true;
        assert_eq!(preview_provenance(&p), "title (frozen)");
        p.source = PreviewSource::Anchor;
        p.rule = Some("claude-status");
        p.frozen = false;
        assert_eq!(preview_provenance(&p), "anchor/claude-status");
    }

    /// Show both name and command in the attached bar for a named task.
    #[test]
    fn attached_title_shows_name_and_command() {
        assert_eq!(attached_title(&view(None)), "cargo test");
        assert_eq!(
            attached_title(&view(Some("api server"))),
            "api server · cargo test"
        );
    }

    /// The `Ctrl-]` hint for a flagship, which has a single form.
    fn flagship() -> Vec<String> {
        chord_hint(Some(Target::Flagship(2)), &[], 80)
    }

    /// Keep the hints in place and add an active notice after them. When both do
    /// not fit, drop hints until the notice is whole.
    #[test]
    fn attached_bar_adds_the_notice_after_the_hints() {
        let copied = Some("copied 5 chars");
        assert_eq!(
            attached_bar("cargo test", 0, None, Vec::new(), 80),
            "  [attached] cargo test    Ctrl-\\ background"
        );
        assert_eq!(
            attached_bar("cargo test", 0, copied, flagship(), 80),
            "  [attached] cargo test    Ctrl-\\ background · Ctrl-] flagship    copied 5 chars"
        );
        assert_eq!(
            attached_bar("cargo test", 3, None, Vec::new(), 80),
            "  [scroll ↑3] cargo test    Esc live · PgUp/PgDn move · Ctrl-\\ background"
        );
        assert_eq!(
            attached_bar("cargo test", 3, copied, flagship(), 80),
            "  [scroll ↑3] cargo test    Esc live · Ctrl-\\ background    copied 5 chars"
        );
    }

    /// Show the corresponding hint for each destination in live and scrollback bars.
    #[test]
    fn attached_bar_appends_the_chord_segment_for_each_target() {
        let origin = TaskView {
            id: 7,
            ..view(Some("api server"))
        };
        let views = [view(None), origin];
        let cases = [
            (None, None),
            (Some(Target::Flagship(1)), Some("Ctrl-] flagship")),
            (Some(Target::Task(7)), Some("Ctrl-] back to api server")),
            (Some(Target::Dashboard), Some("Ctrl-] back to dashboard")),
        ];
        for (target, want) in cases {
            let chord = chord_hint(target, &views, 120);
            assert_eq!(chord.first().map(String::as_str), want, "{target:?}");
            let tail = want.map_or(String::new(), |c| format!(" · {c}"));
            assert_eq!(
                attached_bar("cargo test", 0, None, chord.clone(), 120),
                format!("  [attached] cargo test    Ctrl-\\ background{tail}")
            );
            assert_eq!(
                attached_bar("cargo test", 3, None, chord, 120),
                format!(
                    "  [scroll ↑3] cargo test    Esc live · PgUp/PgDn move · Ctrl-\\ background{tail}"
                )
            );
        }
    }

    /// Truncate the origin label at the same width as its dashboard row label.
    #[test]
    fn chord_hint_elides_the_origin_at_the_title_budget() {
        let long = "a-very-long-origin-task-name-that-overruns";
        let v = TaskView {
            id: 7,
            ..view(Some(long))
        };
        // 26 columns at 80 wide; cols / 3 below 78.
        for (cols, budget) in [(80usize, 26usize), (60, 20)] {
            let hint = &chord_hint(Some(Target::Task(7)), std::slice::from_ref(&v), cols)[0];
            let label = hint.strip_prefix("Ctrl-] back to ").unwrap();
            assert_eq!(label.width(), budget, "cols {cols}: {hint:?}");
            assert!(label.ends_with('…'), "{hint:?}");
            assert!(
                task_row(&v, None, cols).contains(label),
                "row and hint disagree"
            );
        }
        // Use the command for an unnamed task, consistent with `display_label`.
        let hint = chord_hint(Some(Target::Task(1)), &[view(None)], 80);
        assert_eq!(hint, ["Ctrl-] back to cargo test", "Ctrl-] back"]);
    }

    /// Truncate a long title to keep the hints visible within exactly `cols` columns.
    #[test]
    fn attached_bar_elides_the_title_before_the_hints() {
        let title = format!(
            "claude · {}",
            "claude --dangerously-skip-permissions ".repeat(4)
        );
        // Allow 83 columns for the scrollback hints and chord before the title;
        // use a wider terminal for that case.
        for (scrollback, cols) in [(0, 80), (0, 100), (3, 100)] {
            let bar = attached_bar(&title, scrollback, None, flagship(), cols);
            assert!(
                bar.ends_with("Ctrl-\\ background · Ctrl-] flagship"),
                "{bar:?}"
            );
            assert!(bar.contains("…    "), "title not elided: {bar:?}");
            assert_eq!(bar.width(), cols, "{bar:?}");
            assert_eq!(pad(&bar, cols), bar);
        }
    }

    /// A title over the 12-column floor, as used in the expected bars below.
    const API: &str = "api server · claude --model opus";
    const COPIED: &str = "copied 5 chars";
    const PASTE: &str = "paste dropped: 8.1 MiB exceeds the 8 MiB limit";

    /// Build the `Ctrl-]` hint for `target`, where task 7 is `web client` and
    /// task 8 has a wide name over the label budget.
    fn chord_for(target: Option<Target>, cols: usize) -> Vec<String> {
        let named = |id, name| TaskView {
            id,
            ..view(Some(name))
        };
        let views = [
            named(7, "web client"),
            named(8, "日本語の長いタスク名がここに続いています"),
        ];
        chord_hint(target, &views, cols)
    }

    /// Check the bar at the widths where an element goes, by priority.
    #[test]
    fn attached_bar_drops_elements_by_priority() {
        let flagship = Some(Target::Flagship(2));
        let client = Some(Target::Task(7));
        #[rustfmt::skip]
        let cases = [
            // Live, with a flagship to go to
            (80, 0, flagship, None, "  [attached] api server · claude --model…    Ctrl-\\ background · Ctrl-] flagship"),
            (60, 0, flagship, None, "  [attached] api server · claude --mod…    Ctrl-\\ background"),
            // The title goes before the way out: 46 columns hold both.
            (46, 0, flagship, None, "  [attached] api server …    Ctrl-\\ background"),
            (45, 0, flagship, None, "  [attached]    Ctrl-\\ background"),
            (33, 0, flagship, None, "  [attached]    Ctrl-\\ background"),
            (32, 0, flagship, None, "  [attached]"),
            // Live, with a task to go back to
            (80, 0, client, None, "  [attached] api server · clau…    Ctrl-\\ background · Ctrl-] back to web client"),
            (70, 0, client, None, "  [attached] api server · claude -…    Ctrl-\\ background · Ctrl-] back"),
            (60, 0, client, None, "  [attached] api server …    Ctrl-\\ background · Ctrl-] back"),
            // Scrolled back
            (120, 128, flagship, None, "  [scroll ↑128] api server · claude --model opus    Esc live · PgUp/PgDn move · Ctrl-\\ background · Ctrl-] flagship"),
            (80, 128, flagship, None, "  [scroll ↑128] api server · c…    Esc live · PgUp/PgDn move · Ctrl-\\ background"),
            (60, 128, flagship, None, "  [scroll ↑128] api server …    Esc live · Ctrl-\\ background"),
            // The `Ctrl-]` hint takes both its steps before the next hint goes.
            (91, 128, client, None, "  [scroll ↑128] api server …    Esc live · PgUp/PgDn move · Ctrl-\\ background · Ctrl-] back"),
            (90, 128, client, None, "  [scroll ↑128] api server · claude --mo…    Esc live · PgUp/PgDn move · Ctrl-\\ background"),
            (108, 128, client, Some(COPIED), "  [scroll ↑128] api server · claude --mo…    Esc live · PgUp/PgDn move · Ctrl-\\ background    copied 5 chars"),
            // 47 columns hold both hints, 46 only the way back to live output.
            (47, 128, flagship, None, "  [scroll ↑128]    Esc live · Ctrl-\\ background"),
            (46, 128, flagship, None, "  [scroll ↑128]    Esc live"),
            // A refused paste
            (120, 0, flagship, Some(PASTE), "  [attached] api server · clau…    Ctrl-\\ background · Ctrl-] flagship    paste dropped: 8.1 MiB exceeds the 8 MiB limit"),
            (80, 0, flagship, Some(PASTE), "  [attached] api server · cla…    paste dropped: 8.1 MiB exceeds the 8 MiB limit"),
            (60, 0, flagship, Some(PASTE), "  paste dropped: 8.1 MiB exceeds the 8 MiB limit"),
            // With a short notice, the hints go in the same order as without one.
            (80, 0, client, Some(COPIED), "  [attached] api server · …    Ctrl-\\ background · Ctrl-] back    copied 5 chars"),
            (100, 128, flagship, Some(COPIED), "  [scroll ↑128] api server · cla…    Esc live · PgUp/PgDn move · Ctrl-\\ background    copied 5 chars"),
            (60, 128, flagship, Some(COPIED), "  [scroll ↑128] api server · …    Esc live    copied 5 chars"),
            // Scrolled back, all the hints go before the title does.
            (80, 128, flagship, Some(PASTE), "  [scroll ↑128] api server · …    paste dropped: 8.1 MiB exceeds the 8 MiB limit"),
            // The notice is cut only when alone.
            (48, 0, flagship, Some(PASTE), "  paste dropped: 8.1 MiB exceeds the 8 MiB limit"),
            (40, 0, flagship, Some(PASTE), "  paste dropped: 8.1 MiB exceeds the 8 …"),
        ];
        for (cols, scrollback, target, notice, want) in cases {
            let got = attached_bar(API, scrollback, notice, chord_for(target, cols), cols);
            assert_eq!(got, want, "cols {cols}");
        }
    }

    /// Leave a bar that fits whole as it was when we cut it from the right.
    #[test]
    fn attached_bar_that_fits_whole_is_unchanged() {
        const EMOJI: &str = "\u{26A0}\u{FE0F} deploy";
        #[rustfmt::skip]
        let cases = [
            (API, 0, None, "  [attached] api server · claude --model opus    Ctrl-\\ background"),
            (API, 0, Some(Target::Flagship(2)), "  [attached] api server · claude --model opus    Ctrl-\\ background · Ctrl-] flagship"),
            (API, 0, Some(Target::Task(7)), "  [attached] api server · claude --model opus    Ctrl-\\ background · Ctrl-] back to web client"),
            (API, 0, Some(Target::Dashboard), "  [attached] api server · claude --model opus    Ctrl-\\ background · Ctrl-] back to dashboard"),
            (API, 128, None, "  [scroll ↑128] api server · claude --model opus    Esc live · PgUp/PgDn move · Ctrl-\\ background"),
            (API, 128, Some(Target::Flagship(2)), "  [scroll ↑128] api server · claude --model opus    Esc live · PgUp/PgDn move · Ctrl-\\ background · Ctrl-] flagship"),
            (API, 128, Some(Target::Task(7)), "  [scroll ↑128] api server · claude --model opus    Esc live · PgUp/PgDn move · Ctrl-\\ background · Ctrl-] back to web client"),
            (API, 128, Some(Target::Dashboard), "  [scroll ↑128] api server · claude --model opus    Esc live · PgUp/PgDn move · Ctrl-\\ background · Ctrl-] back to dashboard"),
            ("top", 0, None, "  [attached] top    Ctrl-\\ background"),
            (EMOJI, 0, None, "  [attached] \u{26A0}\u{FE0F} deploy    Ctrl-\\ background"),
            ("進捗を見る", 0, None, "  [attached] 進捗を見る    Ctrl-\\ background"),
        ];
        for (title, scrollback, target, old) in cases {
            for cols in old.width()..=200 {
                let got = attached_bar(title, scrollback, None, chord_for(target, cols), cols);
                assert_eq!(got, old, "cols {cols}");
            }
        }
    }

    /// Cut a title at display columns, not characters.
    #[test]
    fn attached_bar_cuts_wide_titles_within_their_columns() {
        let cjk = "日本語のビルド · 進捗を見る --watch";
        for (cols, want) in [
            (80, "日本語のビルド · 進捗を見る…"),
            // る needs two columns and one is left: the bar ends a column short.
            (79, "日本語のビルド · 進捗を見…"),
            (78, "日本語のビルド · 進捗を見…"),
        ] {
            let bar = attached_bar(cjk, 0, None, flagship(), cols);
            let want = format!("  [attached] {want}    Ctrl-\\ background · Ctrl-] flagship");
            assert_eq!(bar, want, "cols {cols}");
        }
        // The sign takes two columns: 12 are left for the title.
        let sign = "\u{26A0}\u{FE0F} deploy the staging cluster";
        assert_eq!(
            attached_bar(sign, 0, None, flagship(), 64),
            "  [attached] \u{26A0}\u{FE0F} deploy t…    Ctrl-\\ background · Ctrl-] flagship"
        );
    }

    /// List the hints drawn in `bar`. Fail when a hint or the notice is partial,
    /// or when the tag is cut, while anything else is still drawn.
    fn whole_hints(bar: &str, tag: &str, notice: Option<&str>, chord: &[String]) -> Vec<String> {
        // No title used here holds four spaces in a row.
        let mut parts: Vec<&str> = bar.trim_start().split("    ").collect();
        let alone = notice.unwrap_or(tag);
        if parts.len() == 1 && !parts[0].starts_with(alone) {
            let kept = parts[0].trim_end_matches('…');
            assert!(alone.starts_with(kept), "wrong element left: {bar:?}");
            return Vec::new();
        }
        if notice.is_some() {
            assert_eq!(parts.pop(), notice, "notice cut with room to shed: {bar:?}");
            if parts.is_empty() {
                return Vec::new();
            }
        }
        assert!(parts[0].starts_with(tag), "tag cut or lost: {bar:?}");
        assert!(parts.len() <= 2, "{bar:?}");
        let hints: Vec<String> = parts
            .get(1)
            .map_or_else(Vec::new, |h| h.split(" · ").map(str::to_string).collect());
        for hint in &hints {
            assert!(
                ["Esc live", "PgUp/PgDn move", "Ctrl-\\ background"].contains(&hint.as_str())
                    || chord.contains(hint),
                "partial hint {hint:?}: {bar:?}"
            );
        }
        hints
    }

    /// At every width, stay inside the terminal and draw hints whole. As the
    /// terminal widens, never lose a hint or return to its shorter form.
    #[test]
    fn attached_bar_gains_hints_and_never_loses_one_as_it_widens() {
        let titles = [
            "top",
            API,
            "日本語のビルド · 進捗を見る --watch",
            "\u{26A0}\u{FE0F} \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467} 1\u{FE0F}\u{20E3} deploy --all",
        ];
        let targets = [
            None,
            Some(Target::Flagship(2)),
            Some(Target::Task(7)),
            Some(Target::Task(8)),
            Some(Target::Dashboard),
        ];
        for title in titles {
            for (scrollback, tag) in [(0, "[attached]"), (128, "[scroll ↑128]")] {
                for target in targets {
                    for notice in [None, Some(COPIED), Some(PASTE)] {
                        let mut before = [0; 4];
                        for cols in 0..=200 {
                            let chord = chord_for(target, cols);
                            let bar = attached_bar(title, scrollback, notice, chord.clone(), cols);
                            let case = format!("cols {cols}: {bar:?}");
                            assert!(bar.width() <= cols, "{case}");
                            let hints = whole_hints(&bar, tag, notice, &chord);
                            // Rank each hint: 0 when absent, higher for a longer form.
                            let rank = |start: &str| {
                                let hint = hints.iter().find(|h| h.starts_with(start));
                                hint.map_or(0, |h| h.chars().count().min("Ctrl-] back to".len()))
                            };
                            let now = ["Esc", "PgUp", "Ctrl-\\", "Ctrl-]"].map(rank);
                            for (now, before) in now.iter().zip(before) {
                                assert!(*now >= before, "hint lost or shortened at {case}");
                            }
                            before = now;
                        }
                        // Every hint is up on a wide terminal.
                        let scrolled = scrollback > 0;
                        let want = [scrolled, scrolled, true, target.is_some()];
                        assert_eq!(before.map(|rank| rank > 0), want, "{title:?} {target:?}");
                    }
                }
            }
        }
    }

    /// Show the dashboard chord hint only with a flagship destination.
    #[test]
    fn dashboard_hint_names_the_chord_only_for_a_flagship() {
        let base = "  ↑↓ select · enter attach · space peek · ? guide";
        assert_eq!(dashboard_hint(None, 80), base);
        assert_eq!(
            dashboard_hint(Some(Target::Flagship(3)), 80),
            format!("{base} · Ctrl-] flagship")
        );
        assert_eq!(dashboard_hint(Some(Target::Dashboard), 80), base);
        assert_eq!(dashboard_hint(Some(Target::Task(3)), 80), base);
    }

    /// Drop the dashboard hints by priority and keep the way to the guide.
    #[test]
    fn dashboard_hint_drops_elements_by_priority() {
        let flagship = Some(Target::Flagship(3));
        let cases = [
            (
                67,
                "  ↑↓ select · enter attach · space peek · ? guide · Ctrl-] flagship",
            ),
            (66, "  ↑↓ select · enter attach · space peek · ? guide"),
            (48, "  enter attach · space peek · ? guide"),
            (36, "  enter attach · ? guide"),
            (23, "  ? guide"),
            (8, "  ? gui…"),
        ];
        for (cols, want) in cases {
            assert_eq!(dashboard_hint(flagship, cols), want, "cols {cols}");
        }

        let parts: [(&str, &[&str]); 5] = [
            ("", &["↑↓ select"]),
            (" · ", &["enter attach"]),
            (" · ", &["space peek"]),
            (" · ", &["? guide"]),
            (" · ", &["Ctrl-] flagship"]),
        ];
        check_bar(cases[0].1, &parts, 3, |cols| dashboard_hint(flagship, cols));
        check_bar(cases[1].1, &parts[..4], 3, |cols| {
            dashboard_hint(None, cols)
        });

        // Fit the drawn footer to the terminal.
        let mut app = App::new_foreground(24, 60);
        app.views = vec![TaskView {
            flagship: true,
            ..view(None)
        }];
        let mut out = Vec::new();
        render(&mut out, &mut app).unwrap();
        assert_eq!(painted_lines(&out).last().unwrap().trim_end(), cases[1].1);
    }

    /// Place marks at the left of the indent, tag before flag; preserve other cells.
    #[test]
    fn task_row_marks_occupy_the_indent_without_shifting() {
        for cols in [40usize, 80] {
            let plain = task_row(&timed_view(Lifecycle::Active, None, None), None, cols);
            for (tagged, flagship) in [(false, false), (true, false), (false, true), (true, true)] {
                let mut v = timed_view(Lifecycle::Active, None, None);
                v.tagged = tagged;
                v.flagship = flagship;
                let row = task_row(&v, None, cols);
                assert_eq!(row.width(), cols, "{row:?}");
                let cells: Vec<char> = row.chars().collect();
                let want = match (tagged, flagship) {
                    (false, false) => [' ', ' '],
                    (true, false) => ['◆', ' '],
                    (false, true) => ['⚑', ' '],
                    (true, true) => ['◆', '⚑'],
                };
                assert_eq!(cells[..2], want, "{row:?}");
                assert_eq!(cells[2], '✻', "{row:?}");
                // Compare all columns after the gutter with the unmarked row.
                let rest = |r: &str| r.chars().skip(2).collect::<String>();
                assert_eq!(rest(&row), rest(&plain));
            }
        }
    }

    /// Draw the digit in the tag column, with or without a tag. Preserve `⚑`
    /// when present and leave every later cell unchanged.
    #[test]
    fn task_row_jump_label_takes_the_tag_column() {
        for (tagged, flagship, want) in [
            (true, false, ['3', ' ']),
            (true, true, ['3', '⚑']),
            (false, false, ['3', ' ']),
        ] {
            let mut v = timed_view(Lifecycle::Active, None, None);
            v.tagged = tagged;
            v.flagship = flagship;
            let marked = task_row(&v, None, 80);
            let row = task_row(&v, Some('3'), 80);
            assert_eq!(row.width(), 80, "{row:?}");
            let cells: Vec<char> = row.chars().collect();
            assert_eq!(cells[..2], want, "{row:?}");
            let rest = |r: &str| r.chars().skip(2).collect::<String>();
            assert_eq!(rest(&row), rest(&marked));
        }
    }

    /// List `'` immediately after `M` under Navigate.
    #[test]
    fn guide_lists_the_jump_key_after_next_tagged() {
        let keys: Vec<&str> = GUIDE.iter().map(|e| e.key).collect();
        let at = |k: &str| keys.iter().position(|x| *x == k).unwrap();
        assert_eq!(at("'"), at("M") + 1);
        assert_eq!(GUIDE[at("'")].group, "Navigate");
    }

    /// List `U` immediately after `r` under Act.
    #[test]
    fn guide_lists_the_upgrade_key_after_rerun() {
        let keys: Vec<&str> = GUIDE.iter().map(|e| e.key).collect();
        let at = |k: &str| keys.iter().position(|x| *x == k).unwrap();
        assert_eq!(at("U"), at("r") + 1);
        assert_eq!(GUIDE[at("U")].group, "Act");
    }

    /// List both flagship keys in the guide under their respective groups.
    #[test]
    fn guide_lists_the_flagship_keys_in_their_groups() {
        let group_of = |key: &str| GUIDE.iter().find(|e| e.key == key).map(|e| e.group);
        assert_eq!(group_of("]"), Some("Organize"));
        assert_eq!(group_of("Ctrl-]"), Some("Attached"));
        let keys: Vec<&str> = GUIDE.iter().map(|e| e.key).collect();
        let at = |k: &str| keys.iter().position(|x| *x == k).unwrap();
        assert_eq!(at("]"), at("m") + 1);
        assert_eq!(at("Ctrl-]"), at("Ctrl-\\") + 1);
    }

    /// Prefer an active notice over status text in the dashboard command row.
    #[test]
    fn transient_line_prefers_the_notice_over_the_status() {
        assert_eq!(
            transient_line(Some("copied 5 chars"), Some("saved 'x': 1 command(s)")),
            Some("  copied 5 chars".to_string())
        );
        assert_eq!(
            transient_line(None, Some("saved 'x': 1 command(s)")),
            Some("  saved 'x': 1 command(s)".to_string())
        );
        assert_eq!(transient_line(None, None), None);
    }

    /// Exactly the active mode's label is bold in the strip, every other strip run
    /// (labels and separators) is dim, and the text on both sides stays bold. The
    /// shorter strip is the active mode, in bold.
    #[test]
    fn header_strip_bolds_only_the_active_mode() {
        for active in [GroupMode::State, GroupMode::Dir, GroupMode::Custom] {
            let mut runs = header_runs(&[], active, true, None, 52);
            let plain: String = runs.iter().map(|(t, _)| t.as_str()).collect();
            assert_eq!(
                plain,
                "  fleetcom      by state · dir · custom · foreground"
            );
            let head = ("  fleetcom      by ".to_string(), Attribute::Bold);
            let tail = (" · foreground".to_string(), Attribute::Bold);
            assert_eq!(runs.pop().unwrap(), tail);
            assert_eq!(runs.remove(0), head);
            for (text, attr) in &runs {
                let expect = if text == active.label() {
                    Attribute::Bold
                } else {
                    Attribute::Dim
                };
                assert_eq!(*attr, expect, "run {text:?} with active {active:?}");
            }

            let mode = (active.label().to_string(), Attribute::Bold);
            assert_eq!(
                header_runs(&[], active, true, None, 51),
                [head, mode, tail],
                "{active:?}"
            );
        }
    }
}
