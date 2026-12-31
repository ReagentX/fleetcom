//! Messages shared by the client and core, including their Unix-socket encoding.

use std::{
    ffi::{OsStr, OsString},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};

use crate::frame::{KIND_CONTROL, KIND_HELLO, KIND_SCREEN};

/// Wire-protocol version; mismatched peers are rejected during the handshake.
pub const PROTOCOL_VERSION: u32 = 18;

/// Reserved dashboard label for tasks without a custom group.
pub const UNASSIGNED: &str = "Unassigned";

/// Environment and working directory supplied by the launching client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchContext {
    pub env: Vec<(OsString, OsString)>,
    /// Base directory for relative session-recipe paths.
    pub cwd: PathBuf,
}

impl LaunchContext {
    /// Capture this process's environment and current directory.
    pub fn here() -> Self {
        Self {
            env: std::env::vars_os().collect(),
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        }
    }
}

/// Look up `key` in a captured environment slice (the [`LaunchContext::env`]
/// shape every spawn path carries).
pub fn env_get<'a>(env: &'a [(OsString, OsString)], key: &str) -> Option<&'a OsStr> {
    env.iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_os_str())
}

/// For sockets and locks, read the process environment and reject an empty
/// value in `resolve_runtime_dir`. For captures, read the launch context
/// and fall back to `runtime_root`. Keep the two fallback paths separate.
pub const FLEETCOM_RUNTIME_DIR: &str = "FLEETCOM_RUNTIME_DIR";

/// A client→core request. Every mutation of the task set is one of these; the
/// client never touches a `Task` directly. Fire-and-forget: results come back
/// as `Event`s, never as return values. The handshake uses `KIND_HELLO`, not a
/// command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Run `command` under `$SHELL -c` in `cwd`; `group` is the initial
    /// dashboard assignment.
    Spawn {
        command: String,
        cwd: PathBuf,
        group: Option<String>,
    },
    /// Launch a registered agent as a managed task in `cwd`. Accept a program word from
    /// `Event::Agents`, never a path. Check the core's registry and resolve the binary on
    /// the launch context's `PATH` at spawn time.
    SpawnAgent {
        agent: String,
        cwd: PathBuf,
        group: Option<String>,
    },
    /// Signal-kill a live task's process group; classify it as Completed on reap.
    Kill { id: u64 },
    /// Drop a task from the set entirely (used on already-finished tasks).
    Remove { id: u64 },
    /// Re-run a finished task with the same id, cwd, tag, group, and name. For a literal
    /// task, rerun the exact text; for a managed task, resume the captured session. Reject
    /// this request for running tasks.
    Restart { id: u64 },
    /// Replace a live managed agent at rest if we find a different binary on the launch
    /// `PATH`. Terminate the agent, wait for it to exit, and relaunch in place with
    /// the same conversation if it has one. Reject the request while the agent is
    /// working or waiting on the user.
    Upgrade { id: u64 },
    /// Set the manual "in use" tag.
    Tag { id: u64, on: bool },
    /// Mark the flagship, displacing any prior mark, or clear it for `None`.
    /// Clear the mark in the core after task completion or removal.
    Flagship { id: Option<u64> },
    /// Set a task's group; clear to unassigned for `None`.
    SetGroup { id: u64, group: Option<String> },
    /// Set a task's display name; clear it for `None`.
    SetName { id: u64, name: Option<String> },
    /// Client terminal resized: `rows`×`cols` is the PTY *content* size. The
    /// client has already subtracted the row it reserves for its status bar.
    Resize { rows: u16, cols: u16 },
    /// Stream this task's screen (attach or peek), or `None` to stop.
    /// `attached` permits clipboard forwarding from the watched task.
    Watch { id: Option<u64>, attached: bool },
    /// Clipboard paste for a task. The core reads the child's bracketed-paste
    /// mode (DECSET 2004) from its emulator to choose between paste markers
    /// and newline conversion.
    Paste { id: u64, bytes: Vec<u8> },
    /// One mouse action over an attached task. `col`/`row` are 0-based pane cells.
    /// Routing is core-side for the same reason as `Paste`: the child's mouse-protocol
    /// mode, encoding, and alternate-scroll state are stored in its emulator and
    /// required to determine whether and how to encode the action.
    Mouse {
        id: u64,
        kind: MouseKind,
        col: u16,
        row: u16,
    },
    /// One key press over an attached task. The core encodes it using the
    /// child's cursor-key mode.
    Key { id: u64, code: Key, mods: Mods },
    /// Move a task's scrollback viewport.
    Scrollback { id: u64, action: ScrollAction },
    /// Write the current task set as a named session recipe.
    SaveSession { name: String },
    /// Spawn every command in a named recipe, each in its (existing) dir.
    LoadSession { name: String },
    /// Spawn every command in the recovery snapshot identified by a listed
    /// filename stem.
    LoadRecovery { stem: String },
    /// Ask for the saved recipe names; answered with `Event::Sessions`. Listing
    /// is core-side like save/load, so the picker shows the same dir they use.
    ListSessions,
    /// Kill every task (the quit path).
    Shutdown,
}

/// A `Command::Scrollback` movement in history rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollAction {
    Up(u16),
    Down(u16),
    Top,
    Live,
}

/// A mouse button in a `Command::Mouse`. Values match xterm button codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseBtn {
    Left = 0,
    Middle = 1,
    Right = 2,
}

/// What a `Command::Mouse` reports. Wheel notches carry no button; presses,
/// drags, and releases carry the button they happened with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKind {
    WheelUp,
    WheelDown,
    Press(MouseBtn),
    Drag(MouseBtn),
    Release(MouseBtn),
}

/// A key code carried by [`Command::Key`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    /// Function-key number. Encode `1..=12`; emit nothing for other values.
    F(u8),
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    Enter,
    Tab,
    BackTab,
    Backspace,
    Esc,
}

/// The Shift, Alt, and Control state carried by [`Command::Key`]. For
/// [`Key::Char`], the client folds Shift into the character itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Mods {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

/// A core→client message. The client keeps a local mirror of the task set and
/// the watched screen, updated only by these.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The daemon accepted a compatible hello frame and stored its launch context.
    HelloOk,
    /// Registered program words found on the launch context's `PATH`, in registry order.
    /// Send the complete list on every context install, including an empty list when none
    /// are found, to replace the previous list on reconnect. Keep binary paths in the core.
    Agents(Vec<String>),
    /// Full task-set snapshot; replaces the client's mirror wholesale.
    Tasks(Vec<TaskView>),
    /// The watched task's current screen (attach/peek source).
    Screen(ScreenView),
    /// A one-line notice for the status line (save/load result, spawn error).
    Status(String),
    /// The id assigned to a direct `Spawn` or `SpawnAgent`. This event precedes the next task
    /// snapshot containing that id. Session and recovery loads do not emit it.
    Spawned { id: u64 },
    /// The reply to `ListSessions`: saved session-recipe names (sorted) and
    /// recovery snapshots (newest first).
    Sessions {
        names: Vec<String>,
        recovery: Vec<RecoveryEntry>,
    },
    /// A decoded OSC 52 clipboard store from the attached task.
    ClipboardCopy {
        id: u64,
        kind: ClipboardKind,
        text: String,
    },
}

/// Clipboard target identified by an OSC 52 selector byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardKind {
    /// The system clipboard (selector byte `c`).
    Clipboard,
    /// The primary selection (selector byte `p`).
    Primary,
    /// The select buffer (selector byte `s`).
    Selection,
}

impl ClipboardKind {
    /// OSC 52 selector used for this target and the protocol `clip` tag.
    pub fn selector(self) -> &'static str {
        match self {
            Self::Clipboard => "c",
            Self::Primary => "p",
            Self::Selection => "s",
        }
    }

    /// Parse an exact `c`, `p`, or `s` selector from bytes.
    pub fn from_selector(sel: &[u8]) -> Option<Self> {
        match sel {
            b"c" => Some(Self::Clipboard),
            b"p" => Some(Self::Primary),
            b"s" => Some(Self::Selection),
            _ => None,
        }
    }
}

/// Recovery-snapshot metadata sent to the session picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryEntry {
    /// Filename stem used by `LoadRecovery`.
    pub stem: String,
    /// Stored session name, or the filename stem when no name is stored.
    pub label: String,
    /// Command count across the snapshot's directories.
    pub tasks: u32,
    /// Seconds since the snapshot file's mtime; 0 when the mtime is unreadable
    /// or in the future.
    pub age_secs: u64,
}

/// Process-derived lifecycle state, independent of the user's `tagged` intent.
/// `Idle` means no recent output, not that the process is waiting for input.
/// `Stopped` means no process at all: the row was restored from a session
/// file and nothing has run under it in this daemon's lifetime.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lifecycle {
    Active,
    Idle,
    Ok,
    Failed,
    Stopped,
}

impl Lifecycle {
    /// Return the lowercase state value for the protocol's `life` tag.
    pub fn label(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Idle => "idle",
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }

    /// Parse only a string returned by [`Self::label`].
    pub fn from_label(s: &str) -> Option<Self> {
        match s {
            "active" => Some(Self::Active),
            "idle" => Some(Self::Idle),
            "ok" => Some(Self::Ok),
            "failed" => Some(Self::Failed),
            "stopped" => Some(Self::Stopped),
            _ => None,
        }
    }

    /// Whether the process has exited (`Ok`, `Failed`) or was never started
    /// (`Stopped`). Use this predicate for `r`, `X`, `]`, and the Completed
    /// section; classify new variants here to keep those decisions consistent.
    pub fn finished(self) -> bool {
        match self {
            Self::Active | Self::Idle => false,
            Self::Ok | Self::Failed | Self::Stopped => true,
        }
    }
}

/// Where a preview's text came from. Declared in ascending authority so the
/// derived `Ord` ranks provenance directly: `Anchor > Title > Marker >
/// Floor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PreviewSource {
    /// The last non-blank row of the live screen, leading whitespace trimmed: the
    /// cascade's fallback when no higher-ranked preview qualifies.
    Floor,
    /// The alternate screen is active with no usable title.
    Marker,
    /// The child's window title. On the alternate screen, use the current captured
    /// title; on the primary screen, require a retained title normalized by the summary
    /// adapter.
    Title,
    /// The cascade's top tier: an OSC 7501 program status or a normalized screen
    /// status.
    Anchor,
}

impl PreviewSource {
    /// Return the lowercase provenance value for the protocol's `src` tag.
    pub fn label(self) -> &'static str {
        match self {
            Self::Floor => "floor",
            Self::Marker => "marker",
            Self::Title => "title",
            Self::Anchor => "anchor",
        }
    }

    /// Parse only a string returned by [`Self::label`].
    pub fn from_label(s: &str) -> Option<Self> {
        match s {
            "floor" => Some(Self::Floor),
            "marker" => Some(Self::Marker),
            "title" => Some(Self::Title),
            "anchor" => Some(Self::Anchor),
            _ => None,
        }
    }
}

/// A resolved dashboard preview sent as part of [`TaskView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    pub text: String,
    pub source: PreviewSource,
    /// Matcher ID for an Anchor preview; `None` for other sources. This field is not
    /// encoded, so a wire-decoded view is always assigned `None`.
    pub rule: Option<&'static str>,
    /// Whether the preview froze at output-complete and can no longer change.
    pub frozen: bool,
    /// Use `true` for a reported `working` status, an active-turn spinner rule, or a
    /// title frame. Set to `false` for every other reported status, floors, markers,
    /// verbatim titles, and frozen previews.
    pub working: bool,
    /// Whether we identified an agent waiting on the user from a `blocked` report,
    /// approval-menu match, or blocked title. Carry this separately from the matcher ID
    /// because we classify titles without a matcher. The core uses it to refuse upgrades.
    /// Omit it on the wire and decode it as `false`.
    pub awaits_user: bool,
}

impl Preview {
    /// An unfrozen `Floor` preview of `text`.
    pub fn floor(text: String) -> Self {
        Self {
            text,
            source: PreviewSource::Floor,
            rule: None,
            frozen: false,
            working: false,
            awaits_user: false,
        }
    }
}

/// A read-only snapshot of one task: everything a dashboard row needs, with no
/// handle into the live process. Time is pre-reduced to the `*_ago` durations
/// and `lifecycle` is computed by the core from its idle window, so nothing
/// here depends on a process-local `Instant` that a socket peer could not
/// interpret.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskView {
    pub id: u64,
    pub command: String,
    pub cwd: PathBuf,
    pub tagged: bool,
    /// Whether this task is the flagship. True for at most one task per
    /// snapshot, and never for a finished task.
    pub flagship: bool,
    /// Whether this task was launched as a managed agent. If true, `command` is the agent's
    /// program word; use the harness to resume on rerun.
    pub managed: bool,
    /// Dashboard group; `None` means unassigned.
    pub group: Option<String>,
    /// Custom display name; `None` means unnamed.
    pub name: Option<String>,
    pub lifecycle: Lifecycle,
    /// Display text if we found a different agent binary than the one used at launch,
    /// or `None` otherwise. Check only for presence so the daemon can change the
    /// wording without a protocol bump.
    pub upgrade: Option<String>,
    /// The dashboard preview, resolved by the core at snapshot time.
    pub preview: Preview,
    /// Time since the latest stretch of output began: at launch, or at the first
    /// output after the idle window. `Some` only while the task is live.
    pub active_ago: Option<Duration>,
    /// Time since the last output; `Some` only while the task is live. Neither
    /// live age counts an idle task's redraw after a resize as output.
    pub quiet_ago: Option<Duration>,
    /// Time since the exit latched; `Some` only once the task is finished.
    pub finished_ago: Option<Duration>,
}

/// The watched task's screen in the two forms the UI uses. Read `lines` for the
/// peek box and selection; use `formatted` with `cursor` for styled attached
/// rendering. The supervisor sends both only for the watched task, which keeps
/// the extra payload small.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenView {
    pub id: u64,
    pub lines: Vec<String>,
    pub formatted: Vec<u8>,
    pub cursor: (u16, u16),
    pub hide_cursor: bool,
    /// Whether the child requested a mouse protocol.
    pub wants_mouse: bool,
    /// Whether the child is on the alternate screen.
    pub alt_screen: bool,
    /// Whether alternate-screen wheel events may become arrow keys.
    pub alt_scroll: bool,
    /// Rows the viewport is scrolled back from live output.
    pub scrollback: usize,
}

// --- wire format -------------------------------------------------------------
//
// Encode control messages (every `Command`, and every event but `Screen`) as
// jzon: low-frequency and human-debuggable. For the high-frequency `Screen`
// events, append raw `contents_formatted` bytes after a small jzon header to
// avoid expansion into a JSON number array. Decode at the socket peer with
// `decode_*(read_frame(...))`.

/// Encode an `OsStr` as lossless base64 for a JSON string.
fn os_b64(s: &OsStr) -> String {
    B64.encode(s.as_bytes())
}

/// Decode a strictly valid base64 JSON string as an `OsString`.
fn os_from_b64(v: &jzon::JsonValue) -> Option<OsString> {
    Some(OsString::from_vec(B64.decode(v.as_str()?).ok()?))
}

/// Encode a path's Unix bytes as base64 without requiring UTF-8.
fn path_b64(p: &Path) -> String {
    os_b64(p.as_os_str())
}

/// Decode a strictly valid base64 JSON string as a `PathBuf`.
fn path_from_b64(v: &jzon::JsonValue) -> Option<PathBuf> {
    Some(PathBuf::from(os_from_b64(v)?))
}

/// Decode a JSON unsigned integer as `T`, rejecting out-of-range values.
fn num_from<T: TryFrom<u64>>(v: &jzon::JsonValue) -> Option<T> {
    T::try_from(v.as_u64()?).ok()
}

/// Decode an optional boolean flag. Use `false` for missing or null values; reject the
/// message for other non-boolean values. Apply the same rule to session entry marks.
pub fn bool_flag(v: &jzon::JsonValue) -> Option<bool> {
    if v.is_null() {
        return Some(false);
    }
    v.as_bool()
}

/// Decode an optional-string field: missing and null both mean the cleared
/// state (`Some(None)`), a string is the set state, and any other type
/// rejects the message (`None`).
pub fn opt_str(v: &jzon::JsonValue) -> Option<Option<String>> {
    if v.is_null() {
        return Some(None);
    }
    Some(Some(v.as_str()?.to_string()))
}

/// Insert `key` only when the optional field is set; absence encodes `None`
/// on the wire (see [`opt_str`]).
pub fn insert_opt_str(o: &mut jzon::JsonValue, key: &str, val: Option<&str>) {
    if let Some(s) = val {
        let _ = o.insert(key, s);
    }
}

/// Decode an optional unsigned integer. Return unset (`Some(None)`) for missing or
/// null values, the integer for a number, or `None` to reject any other type,
/// mirroring [`opt_str`].
fn opt_u64(v: &jzon::JsonValue) -> Option<Option<u64>> {
    if v.is_null() {
        return Some(None);
    }
    Some(Some(v.as_u64()?))
}

/// Decode an optional duration in whole milliseconds, with [`opt_u64`]'s contract.
fn opt_ms(v: &jzon::JsonValue) -> Option<Option<Duration>> {
    Some(opt_u64(v)?.map(Duration::from_millis))
}

/// Insert `key` only when the optional duration is set; absence encodes
/// `None` on the wire (see [`opt_ms`]).
fn insert_opt_ms(o: &mut jzon::JsonValue, key: &str, val: Option<Duration>) {
    if let Some(d) = val {
        let _ = o.insert(key, d.as_millis() as u64);
    }
}

/// Decode a JSON array of strings one-to-one. Reject the whole array on any non-string
/// member to preserve encoded and decoded positions. A missing or non-array value reads
/// as empty.
fn str_vec(v: &jzon::JsonValue) -> Option<Vec<String>> {
    let mut out = Vec::with_capacity(v.len());
    for m in v.members() {
        out.push(m.as_str()?.to_string());
    }
    Some(out)
}

/// Decode valid recovery entries, treating a missing or non-array value as
/// empty and skipping malformed members independently.
fn recovery_vec(v: &jzon::JsonValue) -> Vec<RecoveryEntry> {
    let mut out = Vec::new();
    for m in v.members() {
        let entry = || -> Option<RecoveryEntry> {
            Some(RecoveryEntry {
                stem: m["stem"].as_str()?.to_string(),
                label: m["label"].as_str()?.to_string(),
                tasks: num_from(&m["tasks"])?,
                age_secs: m["age"].as_u64()?,
            })
        };
        if let Some(e) = entry() {
            out.push(e);
        }
    }
    out
}

/// Serialize a launch context as a `KIND_HELLO` frame.
pub fn encode_hello(ctx: &LaunchContext) -> (u8, Vec<u8>) {
    let mut pairs = jzon::JsonValue::new_array();
    for (k, v) in &ctx.env {
        let _ = pairs.push(jzon::array![os_b64(k), os_b64(v)]);
    }
    let o = jzon::object! {
        "v": PROTOCOL_VERSION,
        "cwd": path_b64(&ctx.cwd),
        "env": pairs,
    };
    (KIND_HELLO, o.dump().into_bytes())
}

/// Parse a `KIND_HELLO` frame into `(version, context)`.
/// Returns `None` for malformed frames or environment entries.
pub fn decode_hello(kind: u8, payload: &[u8]) -> Option<(u32, LaunchContext)> {
    if kind != KIND_HELLO {
        return None;
    }
    let v = jzon::parse(std::str::from_utf8(payload).ok()?).ok()?;
    let mut env = Vec::new();
    for pair in v["env"].members() {
        env.push((os_from_b64(&pair[0])?, os_from_b64(&pair[1])?));
    }
    Some((
        v["v"].as_u32()?,
        LaunchContext {
            env,
            cwd: path_from_b64(&v["cwd"])?,
        },
    ))
}

/// Extract a `KIND_HELLO` frame's claimed version for mismatch reporting, even
/// when its other fields fail [`decode_hello`].
pub fn hello_version(kind: u8, payload: &[u8]) -> Option<u32> {
    if kind != KIND_HELLO {
        return None;
    }
    jzon::parse(std::str::from_utf8(payload).ok()?).ok()?["v"].as_u32()
}

/// Serialize a command to `(kind, payload)` for [`crate::frame::write_frame`].
/// Every command is a jzon control frame tagged by a `"t"` discriminant.
pub fn encode_command(cmd: &Command) -> (u8, Vec<u8>) {
    let o = match cmd {
        Command::Spawn {
            command,
            cwd,
            group,
        } => {
            let mut o = jzon::object! {
                "t": "spawn",
                "command": command.as_str(),
                "cwd": path_b64(cwd),
            };
            insert_opt_str(&mut o, "group", group.as_deref());
            o
        }
        Command::SpawnAgent { agent, cwd, group } => {
            let mut o = jzon::object! {
                "t": "spawn_agent",
                "agent": agent.as_str(),
                "cwd": path_b64(cwd),
            };
            insert_opt_str(&mut o, "group", group.as_deref());
            o
        }
        Command::Kill { id } => jzon::object! { "t": "kill", "id": *id },
        Command::Remove { id } => jzon::object! { "t": "remove", "id": *id },
        Command::Restart { id } => jzon::object! { "t": "restart", "id": *id },
        Command::Upgrade { id } => jzon::object! { "t": "upgrade", "id": *id },
        Command::Tag { id, on } => jzon::object! { "t": "tag", "id": *id, "on": *on },
        // Preserve a cleared mark as JSON null.
        Command::Flagship { id } => jzon::object! { "t": "flagship", "id": *id },
        Command::SetGroup { id, group } => {
            let mut o = jzon::object! { "t": "group", "id": *id };
            // Absence of `g` encodes an unassigned task.
            insert_opt_str(&mut o, "g", group.as_deref());
            o
        }
        Command::SetName { id, name } => {
            let mut o = jzon::object! { "t": "name", "id": *id };
            // Absence of `n` encodes an unnamed task.
            insert_opt_str(&mut o, "n", name.as_deref());
            o
        }
        Command::Resize { rows, cols } => jzon::object! {
            "t": "resize",
            "rows": u64::from(*rows),
            "cols": u64::from(*cols),
        },
        Command::Watch { id, attached } => {
            // Preserve an absent watch ID as JSON null.
            jzon::object! { "t": "watch", "id": *id, "attached": *attached }
        }
        // The paste-size bound in `app` accounts for base64 expansion and
        // the frame limit.
        Command::Paste { id, bytes } => jzon::object! {
            "t": "paste",
            "id": *id,
            "bytes": B64.encode(bytes),
        },
        Command::Mouse { id, kind, col, row } => {
            let (k, btn) = match kind {
                MouseKind::WheelUp => ("wu", None),
                MouseKind::WheelDown => ("wd", None),
                MouseKind::Press(b) => ("p", Some(*b)),
                MouseKind::Drag(b) => ("d", Some(*b)),
                MouseKind::Release(b) => ("r", Some(*b)),
            };
            let mut o = jzon::object! {
                "t": "mouse",
                "id": *id,
                "k": k,
                "col": u64::from(*col),
                "row": u64::from(*row),
            };
            if let Some(b) = btn {
                let _ = o.insert("b", b as u64);
            }
            o
        }
        Command::Key { id, code, mods } => {
            let mut o = jzon::object! { "t": "key", "id": *id };
            // A short tag names the variant; `Char`/`F` carry an extra field.
            let tag = match code {
                Key::Char(c) => {
                    let mut b = [0u8; 4];
                    let _ = o.insert("ch", &*c.encode_utf8(&mut b));
                    "ch"
                }
                Key::F(n) => {
                    let _ = o.insert("n", u64::from(*n));
                    "f"
                }
                Key::Up => "up",
                Key::Down => "dn",
                Key::Left => "lt",
                Key::Right => "rt",
                Key::Home => "home",
                Key::End => "end",
                Key::PageUp => "pgup",
                Key::PageDown => "pgdn",
                Key::Insert => "ins",
                Key::Delete => "del",
                Key::Enter => "ent",
                Key::Tab => "tab",
                Key::BackTab => "btab",
                Key::Backspace => "bs",
                Key::Esc => "esc",
            };
            let _ = o.insert("k", tag);
            // Omit unheld modifiers; `bool_flag` decodes missing fields as false.
            if mods.shift {
                let _ = o.insert("sh", true);
            }
            if mods.alt {
                let _ = o.insert("al", true);
            }
            if mods.ctrl {
                let _ = o.insert("ct", true);
            }
            o
        }
        Command::Scrollback { id, action } => {
            let (a, n) = match action {
                ScrollAction::Up(n) => ("u", Some(*n)),
                ScrollAction::Down(n) => ("d", Some(*n)),
                ScrollAction::Top => ("t", None),
                ScrollAction::Live => ("l", None),
            };
            let mut o = jzon::object! { "t": "sb", "id": *id, "a": a };
            if let Some(n) = n {
                let _ = o.insert("n", u64::from(n));
            }
            o
        }
        Command::SaveSession { name } => jzon::object! { "t": "save", "name": name.as_str() },
        Command::LoadSession { name } => jzon::object! { "t": "load", "name": name.as_str() },
        Command::LoadRecovery { stem } => jzon::object! { "t": "recover", "stem": stem.as_str() },
        Command::ListSessions => jzon::object! { "t": "list" },
        Command::Shutdown => jzon::object! { "t": "shutdown" },
    };
    (KIND_CONTROL, o.dump().into_bytes())
}

/// Parse a command from a received frame. `None` on a wrong kind, non-UTF-8/
/// non-JSON payload, unknown discriminant, or a missing/mistyped field,
/// including out-of-range numerics and invalid base64. The daemon drops a
/// malformed command rather than trusting it.
pub fn decode_command(kind: u8, payload: &[u8]) -> Option<Command> {
    if kind != KIND_CONTROL {
        return None;
    }
    let v = jzon::parse(std::str::from_utf8(payload).ok()?).ok()?;
    let cmd = match v["t"].as_str()? {
        "spawn" => Command::Spawn {
            command: v["command"].as_str()?.to_string(),
            cwd: path_from_b64(&v["cwd"])?,
            // Missing and null group fields both decode as unassigned.
            group: opt_str(&v["group"])?,
        },
        "spawn_agent" => Command::SpawnAgent {
            agent: v["agent"].as_str()?.to_string(),
            cwd: path_from_b64(&v["cwd"])?,
            group: opt_str(&v["group"])?,
        },
        "kill" => Command::Kill {
            id: v["id"].as_u64()?,
        },
        "remove" => Command::Remove {
            id: v["id"].as_u64()?,
        },
        "restart" => Command::Restart {
            id: v["id"].as_u64()?,
        },
        "upgrade" => Command::Upgrade {
            id: v["id"].as_u64()?,
        },
        "tag" => Command::Tag {
            id: v["id"].as_u64()?,
            on: v["on"].as_bool()?,
        },
        "flagship" => Command::Flagship {
            id: opt_u64(&v["id"])?,
        },
        "group" => Command::SetGroup {
            id: v["id"].as_u64()?,
            group: opt_str(&v["g"])?,
        },
        "name" => Command::SetName {
            id: v["id"].as_u64()?,
            name: opt_str(&v["n"])?,
        },
        "resize" => Command::Resize {
            rows: num_from(&v["rows"])?,
            cols: num_from(&v["cols"])?,
        },
        "watch" => Command::Watch {
            id: opt_u64(&v["id"])?,
            // Reject watch frames that do not specify an attachment mode.
            attached: v["attached"].as_bool()?,
        },
        "paste" => Command::Paste {
            id: v["id"].as_u64()?,
            bytes: B64.decode(v["bytes"].as_str()?).ok()?,
        },
        "mouse" => {
            let btn = || -> Option<MouseBtn> {
                match v["b"].as_u64()? {
                    0 => Some(MouseBtn::Left),
                    1 => Some(MouseBtn::Middle),
                    2 => Some(MouseBtn::Right),
                    _ => None,
                }
            };
            Command::Mouse {
                id: v["id"].as_u64()?,
                kind: match v["k"].as_str()? {
                    "wu" => MouseKind::WheelUp,
                    "wd" => MouseKind::WheelDown,
                    "p" => MouseKind::Press(btn()?),
                    "d" => MouseKind::Drag(btn()?),
                    "r" => MouseKind::Release(btn()?),
                    _ => return None,
                },
                col: num_from(&v["col"])?,
                row: num_from(&v["row"])?,
            }
        }
        "key" => {
            let code = match v["k"].as_str()? {
                "ch" => {
                    // Exactly one char: a multi-char string is malformed.
                    let mut it = v["ch"].as_str()?.chars();
                    let c = it.next()?;
                    if it.next().is_some() {
                        return None;
                    }
                    Key::Char(c)
                }
                "f" => Key::F(num_from(&v["n"])?),
                "up" => Key::Up,
                "dn" => Key::Down,
                "lt" => Key::Left,
                "rt" => Key::Right,
                "home" => Key::Home,
                "end" => Key::End,
                "pgup" => Key::PageUp,
                "pgdn" => Key::PageDown,
                "ins" => Key::Insert,
                "del" => Key::Delete,
                "ent" => Key::Enter,
                "tab" => Key::Tab,
                "btab" => Key::BackTab,
                "bs" => Key::Backspace,
                "esc" => Key::Esc,
                _ => return None,
            };
            Command::Key {
                id: v["id"].as_u64()?,
                code,
                mods: Mods {
                    shift: bool_flag(&v["sh"])?,
                    alt: bool_flag(&v["al"])?,
                    ctrl: bool_flag(&v["ct"])?,
                },
            }
        }
        "sb" => Command::Scrollback {
            id: v["id"].as_u64()?,
            action: match v["a"].as_str()? {
                "u" => ScrollAction::Up(num_from(&v["n"])?),
                "d" => ScrollAction::Down(num_from(&v["n"])?),
                "t" => ScrollAction::Top,
                "l" => ScrollAction::Live,
                _ => return None,
            },
        },
        "save" => Command::SaveSession {
            name: v["name"].as_str()?.to_string(),
        },
        "load" => Command::LoadSession {
            name: v["name"].as_str()?.to_string(),
        },
        "recover" => Command::LoadRecovery {
            stem: v["stem"].as_str()?.to_string(),
        },
        "list" => Command::ListSessions,
        "shutdown" => Command::Shutdown,
        _ => return None,
    };
    Some(cmd)
}

/// Serialize an event to `(kind, payload)`. Every event but `Screen` is a jzon
/// control frame; `Screen` is a `KIND_SCREEN` frame (`[u32 header_len][jzon header]
/// [raw formatted bytes]`), so the formatted firehose stays raw.
pub fn encode_event(ev: &Event) -> (u8, Vec<u8>) {
    let o = match ev {
        Event::HelloOk => jzon::object! { "t": "hello_ok" },
        Event::Agents(agents) => jzon::object! {
            "t": "agents",
            "agents": agents.iter().map(String::as_str).collect::<Vec<_>>(),
        },
        Event::Tasks(views) => {
            let mut arr = jzon::JsonValue::new_array();
            for tv in views {
                let mut o = jzon::JsonValue::new_object();
                let _ = o.insert("id", tv.id);
                let _ = o.insert("command", tv.command.as_str());
                let _ = o.insert("cwd", path_b64(&tv.cwd));
                let _ = o.insert("tagged", tv.tagged);
                let _ = o.insert("flagship", tv.flagship);
                let _ = o.insert("managed", tv.managed);
                // Group and name fields are present only when set.
                insert_opt_str(&mut o, "group", tv.group.as_deref());
                insert_opt_str(&mut o, "name", tv.name.as_deref());
                let _ = o.insert("life", tv.lifecycle.label());
                let _ = o.insert("preview", tv.preview.text.as_str());
                // Omit process-local matcher IDs and `awaits_user` from the wire.
                let _ = o.insert("src", tv.preview.source.label());
                let _ = o.insert("frozen", tv.preview.frozen);
                // Include `working` on the wire. The dashboard has no `rule` field from
                // which to derive it.
                let _ = o.insert("working", tv.preview.working);
                // Include `active_ms` and `quiet_ms` while live and `finished_ms`
                // once finished. Omit all ages for stopped tasks.
                insert_opt_ms(&mut o, "active_ms", tv.active_ago);
                insert_opt_ms(&mut o, "quiet_ms", tv.quiet_ago);
                insert_opt_ms(&mut o, "finished_ms", tv.finished_ago);
                // Encode the notice only when set.
                insert_opt_str(&mut o, "upgrade", tv.upgrade.as_deref());
                let _ = arr.push(o);
            }
            jzon::object! { "t": "tasks", "tasks": arr }
        }
        Event::Status(msg) => jzon::object! { "t": "status", "msg": msg.as_str() },
        Event::Spawned { id } => jzon::object! { "t": "spawned", "id": *id },
        Event::Sessions { names, recovery } => {
            let mut rec = jzon::JsonValue::new_array();
            for r in recovery {
                let _ = rec.push(jzon::object! {
                    "stem": r.stem.as_str(),
                    "label": r.label.as_str(),
                    "tasks": u64::from(r.tasks),
                    "age": r.age_secs,
                });
            }
            jzon::object! {
                "t": "sessions",
                "names": names.iter().map(String::as_str).collect::<Vec<_>>(),
                "recovery": rec,
            }
        }
        // Base64 preserves arbitrary clipboard text in the JSON frame.
        Event::ClipboardCopy { id, kind, text } => jzon::object! {
            "t": "clip",
            "id": *id,
            "k": kind.selector(),
            "text": B64.encode(text.as_bytes()),
        },
        Event::Screen(sv) => {
            let header = jzon::object! {
                "id": sv.id,
                "cursor": [u64::from(sv.cursor.0), u64::from(sv.cursor.1)],
                "hide": sv.hide_cursor,
                "mouse": sv.wants_mouse,
                "alt": sv.alt_screen,
                "ascr": sv.alt_scroll,
                "sb": sv.scrollback as u64,
                "lines": sv.lines.iter().map(String::as_str).collect::<Vec<_>>(),
            };
            let hbytes = header.dump().into_bytes();

            let mut payload = Vec::with_capacity(4 + hbytes.len() + sv.formatted.len());
            payload.extend_from_slice(&(hbytes.len() as u32).to_be_bytes());
            payload.extend_from_slice(&hbytes);
            payload.extend_from_slice(&sv.formatted);
            return (KIND_SCREEN, payload);
        }
    };
    (KIND_CONTROL, o.dump().into_bytes())
}

/// Parse an event from a received frame. `None` on any malformed input, mirroring
/// [`decode_command`].
pub fn decode_event(kind: u8, payload: &[u8]) -> Option<Event> {
    match kind {
        KIND_CONTROL => {
            let v = jzon::parse(std::str::from_utf8(payload).ok()?).ok()?;
            match v["t"].as_str()? {
                "hello_ok" => Some(Event::HelloOk),
                // Require an explicit array: an empty menu is an explicit `[]`.
                "agents" if v["agents"].is_array() => Some(Event::Agents(str_vec(&v["agents"])?)),
                "tasks" => {
                    let mut views = Vec::new();
                    for tv in v["tasks"].members() {
                        views.push(TaskView {
                            id: tv["id"].as_u64()?,
                            command: tv["command"].as_str()?.to_string(),
                            cwd: path_from_b64(&tv["cwd"])?,
                            tagged: tv["tagged"].as_bool()?,
                            flagship: tv["flagship"].as_bool()?,
                            managed: tv["managed"].as_bool()?,
                            // Missing and null both mean unassigned/unnamed.
                            group: opt_str(&tv["group"])?,
                            name: opt_str(&tv["name"])?,
                            lifecycle: Lifecycle::from_label(tv["life"].as_str()?)?,
                            upgrade: opt_str(&tv["upgrade"])?,
                            preview: Preview {
                                text: tv["preview"].as_str()?.to_string(),
                                source: PreviewSource::from_label(tv["src"].as_str()?)?,
                                rule: None,
                                frozen: tv["frozen"].as_bool()?,
                                working: tv["working"].as_bool()?,
                                awaits_user: false,
                            },
                            active_ago: opt_ms(&tv["active_ms"])?,
                            quiet_ago: opt_ms(&tv["quiet_ms"])?,
                            finished_ago: opt_ms(&tv["finished_ms"])?,
                        });
                    }
                    Some(Event::Tasks(views))
                }
                "status" => Some(Event::Status(v["msg"].as_str()?.to_string())),
                "spawned" => Some(Event::Spawned {
                    id: v["id"].as_u64()?,
                }),
                "sessions" => Some(Event::Sessions {
                    names: str_vec(&v["names"])?,
                    recovery: recovery_vec(&v["recovery"]),
                }),
                "clip" => {
                    let id = v["id"].as_u64()?;
                    let kind = ClipboardKind::from_selector(v["k"].as_str()?.as_bytes())?;
                    // Reject clipboard payloads that are not valid UTF-8.
                    let text = String::from_utf8(B64.decode(v["text"].as_str()?).ok()?).ok()?;
                    Some(Event::ClipboardCopy { id, kind, text })
                }
                _ => None,
            }
        }
        KIND_SCREEN => {
            let hlen = u32::from_be_bytes(payload.get(0..4)?.try_into().ok()?) as usize;
            let header_bytes = payload.get(4..4 + hlen)?;
            let formatted = payload.get(4 + hlen..)?.to_vec();
            let h = jzon::parse(std::str::from_utf8(header_bytes).ok()?).ok()?;
            let cursor = (num_from(&h["cursor"][0])?, num_from(&h["cursor"][1])?);
            let lines = str_vec(&h["lines"])?;
            Some(Event::Screen(ScreenView {
                id: h["id"].as_u64()?,
                lines,
                formatted,
                cursor,
                hide_cursor: h["hide"].as_bool()?,
                wants_mouse: h["mouse"].as_bool()?,
                alt_screen: h["alt"].as_bool()?,
                alt_scroll: h["ascr"].as_bool()?,
                scrollback: num_from(&h["sb"])?,
            }))
        }
        _ => None,
    }
}

#[cfg(test)]
#[path = "protocol_tests.rs"]
mod tests;
