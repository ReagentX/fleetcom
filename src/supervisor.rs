//! Task ownership, ID allocation, exit reaping, and `Command` handling through
//! `Event` responses. Use only `protocol` types at this boundary, never UI state.
//! In the serving loop, call `apply` for one `Command`, `tick` to reap and emit
//! a task snapshot plus the watched screen, and `drain` to take queued `Event`s.
//! Between clients, call `reap` and `recovery_maintenance` directly in the daemon.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fmt::Write,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, mpsc::Sender},
    time::{Duration, Instant},
};

use crate::{
    core::{Wake, Waker},
    harness::{self, BinaryIdentity, Harness, Intent, assets},
    path,
    protocol::{
        Command, Event, FLEETCOM_RUNTIME_DIR, LaunchContext, Lifecycle, ScreenView, ScrollAction,
        TaskView, UNASSIGNED, env_get,
    },
    session::{self, EntryKind, SessionConfig, SessionEntry},
    task::{Exec, Process, Task, WriteRefused},
};

/// Quiet period after which a live task becomes idle.
const IDLE_AFTER: Duration = Duration::from_secs(10);

/// Per-dimension PTY size limit. Resizes are clamped to `[1, MAX_DIM]` to keep
/// grid dimensions valid and memory bounded.
const MAX_DIM: u16 = 1000;

/// PTY grid-area limit. Geometry-bounded `Screen` payloads fit `MAX_FRAME`
/// with a 25% reserve at this size.
const MAX_CELLS: u32 = 500_000;

// Keep `MAX_CELLS / rows` nonzero for every clamped row count.
const _: () = assert!(MAX_CELLS >= MAX_DIM as u32);

/// Ceiling on live tasks. Each is a PTY (fds) + child + reader thread + a
/// terminal grid, so an unbounded `Spawn` loop or a huge session recipe could
/// exhaust file descriptors and memory. Far above any real fleet: a
/// guardrail, not a working limit.
const MAX_TASKS: usize = 256;

/// Requested launch mode. Preserve literal text and pass it to the shell unchanged; execute
/// managed argv directly without shell parsing.
enum Launch<'a> {
    /// The text the user typed, run verbatim under `$SHELL -c`.
    Literal(&'a str),
    /// Managed agent under fleetcom supervision.
    Managed(ManagedLaunch),
}

/// A managed agent launch: which tool, which binary, which conversation.
struct ManagedLaunch {
    agent: &'static dyn Harness,
    /// Found on the launch context's `PATH` at this spawn; executed as-is.
    binary: PathBuf,
    intent: Intent,
}

/// Maximum literal command length in bytes. Enforce this limit for direct spawns and
/// session loads to bound shell arguments and serialized snapshots. Managed entries contain
/// only a registered program word and a UUID; no cap is needed.
const MAX_COMMAND_LEN: usize = 64 * 1024;

/// Conditions counted as skipped by `materialize`.
const SKIP_REASONS: &str = "missing dir, task limit, or command too long";

/// Recipe-load counts and per-entry diagnostics from `materialize`. Report them together in
/// the summary: only the last status in a client poll is retained, so earlier diagnostics
/// would be overwritten.
#[derive(Default)]
struct LoadOutcome {
    spawned: usize,
    /// Entries restored as rows without a process.
    stopped: usize,
    skipped: usize,
    failed: usize,
    /// Launch notices and failure reasons, in load order.
    notes: Vec<String>,
}

impl LoadOutcome {
    /// Format nonzero stopped, skipped, and failed counts as summary clauses.
    fn clauses(&self) -> Vec<String> {
        let mut parts = Vec::new();
        if self.stopped > 0 {
            parts.push(format!("{} stopped", self.stopped));
        }
        if self.skipped > 0 {
            parts.push(format!("{} skipped ({SKIP_REASONS})", self.skipped));
        }
        if self.failed > 0 {
            parts.push(format!("{} failed to spawn", self.failed));
        }
        parts
    }

    /// Append each distinct note to `summary` once, with a count for repeated notes. For
    /// example, report an unchainable Codex notifier once for all affected entries.
    fn annotate(&self, mut summary: String) -> String {
        let mut distinct: Vec<(&str, usize)> = Vec::new();
        for note in &self.notes {
            match distinct.iter_mut().find(|(n, _)| *n == note) {
                Some((_, count)) => *count += 1,
                None => distinct.push((note, 1)),
            }
        }
        for (note, count) in distinct {
            summary.push_str("; ");
            summary.push_str(note);
            if count > 1 {
                let _ = write!(summary, " ({count} tasks)");
            }
        }
        summary
    }
}

/// Resolve the registered harness and current binary on `launch`'s `PATH`, then build a
/// managed launch that resumes `resume`, or starts fresh without one. Return a diagnostic
/// for the caller if either lookup fails.
fn resolve_agent(
    agent: &str,
    launch: &LaunchContext,
    resume: Option<String>,
) -> Result<ManagedLaunch, String> {
    let h = harness::registered(agent).ok_or_else(|| format!("no agent named {agent:?}"))?;
    let binary = locate_agent(agent, launch).ok_or_else(|| format!("{agent} not found on PATH"))?;
    Ok(ManagedLaunch {
        agent: h,
        binary,
        intent: resume.map_or(Intent::Fresh, Intent::Resume),
    })
}

/// Find the executable for `agent` on `launch`'s `PATH`. Use the same lookup to launch
/// an agent, refresh `binaries`, and recheck staleness before terminating an agent for
/// upgrade. That way we compare against the file we would execute on a rerun.
fn locate_agent(agent: &str, launch: &LaunchContext) -> Option<PathBuf> {
    harness::find_on_path(agent, env_get(&launch.env, "PATH").unwrap_or_default())
}

/// Whether we launched `t` with a different executable than the one in `current`.
/// Require both identities before reporting a live managed task as stale, since false
/// positives teach users to ignore the marker. Resolve the executable anew when
/// rerunning a finished or stopped task.
fn binary_stale(t: &Task, current: &BTreeMap<&'static str, Option<BinaryIdentity>>) -> bool {
    let (Some(h), Some(p)) = (t.harness, &t.process) else {
        return false;
    };
    let now = current.get(h.shape().0).and_then(Option::as_ref);
    p.finished.is_none()
        && p.binary
            .as_ref()
            .zip(now)
            .is_some_and(|(then, now)| then != now)
}

/// Environment variable overriding per-task terminal history depth.
pub const FLEETCOM_SCROLLBACK: &str = "FLEETCOM_SCROLLBACK";

/// Default history rows retained by each task's terminal grid.
const DEFAULT_SCROLLBACK: usize = 2000;

/// Maximum configured history rows per task.
const MAX_SCROLLBACK: usize = 100_000;

/// Process-local value supplied by `--scrollback`.
static SCROLLBACK_FLAG: OnceLock<usize> = OnceLock::new();

/// Install the `--scrollback` flag value. Ignore subsequent calls.
pub fn set_scrollback_flag(lines: usize) {
    let _ = SCROLLBACK_FLAG.set(lines);
}

/// The installed `--scrollback` flag value, if any.
pub fn scrollback_flag() -> Option<usize> {
    SCROLLBACK_FLAG.get().copied()
}

/// Resolve per-task scrollback from the flag, environment, or default.
pub fn resolve_scrollback() -> usize {
    effective_scrollback(
        scrollback_flag(),
        std::env::var(FLEETCOM_SCROLLBACK).ok().as_deref(),
    )
}

/// Resolve explicit scrollback sources. The flag takes precedence; use the default for
/// invalid environment values; clamp overrides; disable history for zero.
fn effective_scrollback(flag: Option<usize>, env: Option<&str>) -> usize {
    flag.or_else(|| env.and_then(|v| v.parse().ok()))
        .map_or(DEFAULT_SCROLLBACK, |lines| lines.min(MAX_SCROLLBACK))
}

/// Grace period between SIGTERM and SIGKILL, shared by all tasks at shutdown.
const KILL_GRACE: Duration = Duration::from_secs(2);

/// Quiet period used to coalesce recipe changes into one recovery write.
const RECOVERY_DEBOUNCE: Duration = Duration::from_secs(2);

/// Interval for detecting stored-command changes that occur without a recipe
/// mutation, such as a newly captured agent resume ID.
const RECOVERY_CADENCE: Duration = Duration::from_secs(60);

/// Refresh interval for agent binaries. Resolve and stat each distinct live managed
/// agent's executable once per interval to limit filesystem work and detect upgrades
/// within seconds.
const BINARY_REFRESH: Duration = Duration::from_secs(5);

/// `TaskView::upgrade` text when we find a different binary than the one used at launch.
const UPGRADE_AVAILABLE: &str = "upgrade available";

/// Refusal unless the run is live, managed, and stale.
const NO_UPGRADE: &str = "no upgrade available";

/// Include the ID we discard on rerun (see [`Task::nothing_to_resume`]). The user
/// may still be able to resume the conversation in another project with that ID.
const STARTED_FRESH: &str = "started fresh, no conversation";

/// Refusal when no launch context is installed.
const NO_LAUNCH_CONTEXT: &str = "no launch context; reconnect and retry";

/// Relaunch to perform in the same reap pass in which we latch the old process's exit.
struct PendingUpgrade {
    /// Run number at termination. Discard the request if the user reruns the task
    /// under the same ID before we complete the upgrade.
    run: u32,
    /// The conversation to resume, or `None` to start fresh. Read the ID before
    /// terminating Claude because it deletes its registry record before exiting.
    resume: Option<String>,
}

/// Why we could not start a replacement process.
enum RelaunchError {
    NoLaunchContext,
    /// Could not find the agent in the registry or its executable on `PATH`.
    Resolve(String),
    Spawn(io::Error),
}

impl std::fmt::Display for RelaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoLaunchContext => f.write_str("no launch context"),
            Self::Resolve(why) => f.write_str(why),
            Self::Spawn(e) => write!(f, "{e}"),
        }
    }
}

/// Maximum stored label length in Unicode scalar values after normalization,
/// shared by group and display-name assignments.
const MAX_LABEL_CHARS: usize = 64;

/// Normalize a user-supplied label (a group or a display name) before storage.
/// Remove control characters, trim surrounding whitespace, and cap the result
/// at [`MAX_LABEL_CHARS`] characters. Empty labels map to `None`.
fn normalize_label(label: Option<String>) -> Option<String> {
    let label = label?;
    let stripped: String = label.chars().filter(|c| !c.is_control()).collect();
    let capped: String = stripped.trim().chars().take(MAX_LABEL_CHARS).collect();
    if capped.is_empty() {
        return None;
    }
    Some(capped)
}

/// Normalize a group and map the reserved [`UNASSIGNED`] label to `None`.
fn normalize_group(name: Option<String>) -> Option<String> {
    normalize_label(name).filter(|g| g != UNASSIGNED)
}

/// Return the 64-bit FNV-1a hash used to separate fallback capture roots. The
/// fixed-width hexadecimal result is a single path-safe component.
fn fnv1a_hex(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Resolve harness configuration from the task's launch environment.
fn harness_home(env: &[(OsString, OsString)], h: &dyn Harness) -> Option<PathBuf> {
    h.resolve_home(&|key| env_get(env, key).map(PathBuf::from))
}

/// Whether `cmd` may change the task set or fields serialized by `session_config`.
/// Match exhaustively to classify the recovery effect of every command variant.
fn affects_recipe(cmd: &Command) -> bool {
    match cmd {
        Command::Spawn { .. }
        | Command::SpawnAgent { .. }
        | Command::Remove { .. }
        | Command::Restart { .. }
        | Command::SetGroup { .. }
        | Command::SetName { .. }
        | Command::Tag { .. }
        | Command::Flagship { .. }
        | Command::LoadSession { .. }
        | Command::LoadRecovery { .. } => true,
        // For `Kill` and `Upgrade`, schedule recovery in `reap` when we latch the exit
        // and start any replacement. We do not serialize the remaining input, view,
        // and meta state in the recipe.
        Command::Kill { .. }
        | Command::Upgrade { .. }
        | Command::Resize { .. }
        | Command::Watch { .. }
        | Command::Paste { .. }
        | Command::Mouse { .. }
        | Command::Key { .. }
        | Command::Scrollback { .. }
        | Command::SaveSession { .. }
        | Command::ListSessions
        | Command::Shutdown => false,
    }
}

/// State for automatic recovery snapshots. Write failures do not interrupt
/// task supervision, and teardown does not write or delete snapshots.
struct Recovery {
    /// Recovery writes are opt-in in unit tests.
    enabled: bool,
    /// Time of the most recent potentially recipe-changing command pending
    /// a debounced pass. Use as the debounce anchor; clear after the pass.
    last_mutation: Option<Instant>,
    /// The start of the most recent cadence interval.
    last_cadence: Instant,
    /// Sessions root, snapshot path, and recipe fingerprint from the last
    /// successful write. Deduplication requires all three and an existing file.
    last_written: Option<(PathBuf, PathBuf, String)>,
    /// Filename stem reused for this supervisor's recovery writes.
    stem: String,
    /// Whether a write failure has been reported since the last successful write.
    failing: bool,
    /// Debounce and content-check intervals.
    debounce: Duration,
    cadence: Duration,
}

impl Recovery {
    fn new() -> Self {
        Self {
            enabled: !cfg!(test),
            last_mutation: None,
            last_cadence: Instant::now(),
            last_written: None,
            stem: session::recovery_stem(std::time::SystemTime::now(), std::process::id()),
            failing: false,
            debounce: RECOVERY_DEBOUNCE,
            cadence: RECOVERY_CADENCE,
        }
    }
}

pub struct Supervisor {
    tasks: Vec<Task>,
    /// Retired runs awaiting process-group cleanup after removal or rerun. Send
    /// TERM at retirement, escalate to KILL in `reap` at grace end, and drop each
    /// run after collecting the leader's zombie. Omit these runs from `tick`
    /// snapshots: remove the row or display its replacement immediately while
    /// cleaning up the old process group in the background.
    ///
    /// Retain each leader's zombie until SIGKILL has been sent: collecting it earlier
    /// would release the process-group ID.
    graveyard: Vec<Process>,
    next_id: u64,
    /// PTY content size (rows already minus the client's status bar). Every task
    /// runs at this size, so attach never reflows.
    rows: u16,
    cols: u16,
    /// History rows used by every task this supervisor spawns.
    scrollback: usize,
    /// The task whose screen the client is watching (attach/peek), or `None`.
    watched: Option<u64>,
    /// Whether the current watch permits clipboard forwarding.
    watch_attached: bool,
    /// The flagship task ID, or `None`. Clear it in `reap` once the task is finished or
    /// absent. Between reaps, the ID may refer to a removed task or one whose exit is not
    /// yet latched. Use `flagship_holder` to check for an unfinished task still in the set.
    flagship: Option<u64>,
    /// The last emitted screen fingerprint. `lines` stays empty because only
    /// emitted copies carry them. Cleared when `watched` changes to force a
    /// fresh screen after attachment.
    last_screen: Option<ScreenView>,
    /// The current client's launch context, used for spawns and session paths.
    /// Spawning is refused until one is installed.
    launch: Option<LaunchContext>,
    events: Vec<Event>,
    /// Handed to every `Process` so its reader thread can wake the core loop when the PTY
    /// produces output. Install the serving loop's sender on connect (`set_waker`) and
    /// drop it on disconnect (`clear_waker`). Between clients it is `None`; task output
    /// is parsed without waking a serving loop.
    waker: Waker,
    /// TERM→KILL escalation window. `KILL_GRACE` in production; a field so tests
    /// shrink it instead of sleeping through real seconds.
    kill_grace: Duration,
    /// Live-task ceiling. Use `MAX_TASKS` in production; lower the field in tests to avoid
    /// opening hundreds of PTYs.
    max_tasks: usize,
    /// Capture assets keyed by canonicalized root and reused for this
    /// supervisor's lifetime.
    capture: BTreeMap<PathBuf, assets::CaptureAssets>,
    /// Automatic fleet-recovery snapshot state.
    recovery: Recovery,
    /// Identity of the executable we would launch for each agent on the current `PATH`.
    /// Key by agents with a live managed run at the last refresh or launched since.
    /// Store `None` if we have no launch context, cannot find the agent, or cannot stat
    /// its executable.
    binaries: BTreeMap<&'static str, Option<BinaryIdentity>>,
    /// When we last rebuilt `binaries`. Rebuild on the next tick if `None`.
    binaries_at: Option<Instant>,
    /// Rebuild interval for `binaries`. Use `BINARY_REFRESH` in production. In tests,
    /// set it to zero to detect replacements on the next tick without sleeping.
    binary_refresh: Duration,
    /// Upgrades awaiting process exit, keyed by task ID. Drop an upgrade when the user
    /// kills or removes the task, and clear the queue at shutdown, so we honor the stop.
    upgrades: BTreeMap<u64, PendingUpgrade>,
}

impl Supervisor {
    pub fn new(rows: u16, cols: u16, scrollback: usize) -> Self {
        Self {
            tasks: Vec::new(),
            graveyard: Vec::new(),
            next_id: 1,
            rows,
            cols,
            scrollback,
            watched: None,
            watch_attached: false,
            flagship: None,
            last_screen: None,
            launch: None,
            events: Vec::new(),
            waker: Arc::new(Mutex::new(None)),
            kill_grace: KILL_GRACE,
            max_tasks: MAX_TASKS,
            capture: BTreeMap::new(),
            recovery: Recovery::new(),
            binaries: BTreeMap::new(),
            binaries_at: None,
            binary_refresh: BINARY_REFRESH,
            upgrades: BTreeMap::new(),
        }
    }

    /// Install the launch context for subsequent spawns and queue the agents found on its
    /// `PATH` as `Event::Agents`. Discover agents on every context install: the daemon may
    /// run for weeks, but a different environment can be supplied by each client. Send an
    /// empty list when no agents are found to clear the previous client's menu on
    /// reconnect.
    pub fn set_launch_context(&mut self, ctx: LaunchContext) {
        let path = env_get(&ctx.env, "PATH").unwrap_or_default();
        let agents = harness::installed(path)
            .into_iter()
            .map(String::from)
            .collect();
        self.events.push(Event::Agents(agents));
        self.launch = Some(ctx);
        // Resolve again before the next snapshot so we compare against the same
        // executables we would use when rerunning a task for this client.
        self.binaries_at = None;
    }

    /// Shrink the TERM→KILL grace so escalation tests run in milliseconds.
    #[cfg(test)]
    pub fn set_kill_grace(&mut self, grace: Duration) {
        self.kill_grace = grace;
    }

    /// Lower the live-task ceiling so limit tests need a handful of tasks.
    #[cfg(test)]
    pub fn set_max_tasks(&mut self, limit: usize) {
        self.max_tasks = limit;
    }

    /// Set the binary refresh interval. Use zero to detect replacements on the next tick.
    #[cfg(test)]
    pub fn set_binary_refresh(&mut self, interval: Duration) {
        self.binary_refresh = interval;
    }

    /// Enable recovery with test-specific timings.
    #[cfg(test)]
    pub fn set_recovery_timing(&mut self, debounce: Duration, cadence: Duration) {
        self.recovery.enabled = true;
        self.recovery.debounce = debounce;
        self.recovery.cadence = cadence;
    }

    /// Install the sender the current serving loop waits on, so task reader
    /// threads (present and future; they share this one slot) wake it on output.
    pub fn set_waker(&self, tx: Sender<Wake>) {
        if let Ok(mut slot) = self.waker.lock() {
            *slot = Some(tx);
        }
    }

    /// Drop the installed sender on disconnect: task threads stop signalling a
    /// defunct loop, and the next client installs its own.
    pub fn clear_waker(&self) {
        if let Ok(mut slot) = self.waker.lock() {
            *slot = None;
        }
    }

    /// Clear connection-owned watch state and restore the watched task's live
    /// viewport before another client connects.
    pub fn clear_watch(&mut self) {
        self.apply(Command::Watch {
            id: None,
            attached: false,
        });
    }

    /// Apply one client request. Fire-and-forget: any result (a save/load
    /// notice, a spawn failure) is queued as `Event::Status`, never returned.
    pub fn apply(&mut self, cmd: Command) {
        // Recipe-affecting command variants arm recovery before validation;
        // fingerprinting filters rejected commands and other no-ops.
        if affects_recipe(&cmd) {
            self.recovery.last_mutation = Some(Instant::now());
        }
        match cmd {
            Command::Spawn {
                command,
                cwd,
                group,
            } => self.spawn(&command, &cwd, group),
            Command::SpawnAgent { agent, cwd, group } => self.spawn_agent(&agent, &cwd, group),
            // Signals, resizes, and viewport moves have no target on a stopped task.
            Command::Kill { id } => {
                // Honor the user's stop by canceling any queued relaunch.
                self.upgrades.remove(&id);
                self.with_task(id, |t| {
                    if let Some(p) = &mut t.process {
                        p.terminate();
                    }
                });
            }
            Command::Remove { id } => {
                self.upgrades.remove(&id);
                if let Some(i) = self.index_of(id)
                    && let Some(p) = self.tasks.remove(i).process
                {
                    self.retire(p);
                }
            }
            Command::Restart { id } => self.rerun(id),
            Command::Upgrade { id } => self.upgrade(id),
            Command::Tag { id, on } => self.with_task(id, |t| t.tagged = on),
            Command::Flagship { id } => self.flagship = id,
            Command::SetGroup { id, group } => {
                self.with_task(id, |t| t.group = normalize_group(group));
            }
            Command::SetName { id, name } => self.with_task(id, |t| t.name = normalize_label(name)),
            Command::Resize { rows, cols } => {
                // Clamp each dimension first, then preserve rows and reduce
                // columns when the grid exceeds `MAX_CELLS`. The constant
                // assertion keeps the quotient nonzero; this branch also
                // guarantees the quotient is below `cols` and fits `u16`.
                self.rows = rows.clamp(1, MAX_DIM);
                self.cols = cols.clamp(1, MAX_DIM);
                if u32::from(self.rows) * u32::from(self.cols) > MAX_CELLS {
                    self.cols = (MAX_CELLS / u32::from(self.rows)) as u16;
                }
                for p in self.tasks.iter().filter_map(|t| t.process.as_ref()) {
                    let _ = p.resize(self.rows, self.cols);
                }
            }
            Command::Watch { id, attached } => {
                // Preserve the viewport when only the attachment mode changes.
                if id != self.watched
                    && let Some(old) = self.watched
                    && let Some(t) = self.by_id_mut(old)
                    && let Some(p) = &t.process
                {
                    p.scroll_view(ScrollAction::Live);
                }
                if id != self.watched || attached != self.watch_attached {
                    // Discard stores captured before this watch state took effect.
                    if let Some(new) = id
                        && let Some(t) = self.by_id_mut(new)
                        && let Some(p) = &t.process
                    {
                        let _ = p.drain_clipboard();
                    }
                    self.last_screen = None;
                }
                self.watched = id;
                self.watch_attached = attached;
            }
            // Paste and mouse encoding depend on the child's terminal modes,
            // which only the core's emulator can see.
            Command::Paste { id, bytes } => {
                self.deliver(id, "paste", |p| p.send_paste(&bytes));
            }
            Command::Mouse { id, kind, col, row } => {
                self.deliver(id, "mouse input", |p| p.send_mouse(kind, col, row));
            }
            // Encode keys here because the child's cursor-key mode is core-side.
            Command::Key { id, code, mods } => {
                self.deliver(id, "key input", |p| p.send_key(code, mods));
            }
            Command::Scrollback { id, action } => {
                self.with_task(id, |t| {
                    if let Some(p) = &t.process {
                        p.scroll_view(action);
                    }
                });
            }
            Command::SaveSession { name } => self.save_session(&name),
            Command::LoadSession { name } => self.load_session(&name),
            Command::LoadRecovery { stem } => self.load_recovery(&stem),
            Command::ListSessions => self.list_sessions(),
            Command::Shutdown => self.shutdown_all(),
        }
    }

    /// Latch exits, escalate overdue TERM requests, and collect removed tasks.
    pub fn reap(&mut self) {
        let now = Instant::now();
        let mut exited = false;
        for t in &mut self.tasks {
            let Some(p) = &mut t.process else {
                continue;
            };
            let was_live = p.finished.is_none();
            // Swallow a poll error rather than propagate: the task just isn't
            // latched this pass and is retried next. waitid failing is rare and
            // must not take down the loop.
            let _ = p.poll_exit();
            exited |= was_live && p.finished.is_some();
            // Freeze the preview from the complete output and final screen.
            t.finalize_preview();
            if let Some(p) = &mut t.process
                && p.overdue(now, self.kill_grace)
            {
                p.force_kill();
            }
        }
        // Relaunch before taking a snapshot or checking the flagship so we can
        // preserve the mark and avoid displaying the SIGTERM exit.
        self.finish_upgrades();
        // Continue exit handling and escalation for retired runs.
        for t in &mut self.graveyard {
            let _ = t.poll_exit();
            if t.overdue(now, self.kill_grace) {
                t.force_kill();
            }
        }
        self.graveyard.retain_mut(|t| !t.try_collect());
        // Check current state to cover exit, removal, session load, and marks placed on
        // already-finished tasks. Check during reaping because `tick` is not called between
        // clients; otherwise, an exited flagship would remain marked in recovery
        // snapshots until the next connection.
        let cleared = self.flagship.is_some() && self.flagship_holder().is_none();
        if cleared {
            self.flagship = None;
        }
        // Schedule recovery after latching an exit or clearing a flagship mark
        // outside `apply`: persist the new `stopped` flag and omit the cleared mark.
        // Otherwise, a user can restore the old recipe from disk before the 60 s
        // cadence pass.
        if exited || cleared {
            self.recovery.last_mutation = Some(Instant::now());
        }
    }

    /// Return the flagship ID only for a task still in the set with a live process.
    /// Between reaps, the stored ID may refer to a removed task or one whose exit is
    /// not yet latched. Exclude stopped tasks, which have no process to mark.
    fn flagship_holder(&self) -> Option<u64> {
        self.flagship.filter(|&id| {
            self.index_of(id).is_some_and(|i| {
                self.tasks[i]
                    .process
                    .as_ref()
                    .is_some_and(|p| p.finished.is_none())
            })
        })
    }

    /// TERM every owned group, wait one shared grace, then SIGKILL before
    /// collecting leaders. Exited leaders retain their process-group IDs:
    /// their descendants may still need escalation. Existing TERM timers
    /// continue through `reap`; a nonempty fleet waits even if leaders exit.
    /// Collection and PTY teardown never block on live processes or workers.
    fn shutdown_all(&mut self) {
        // Cancel queued relaunches before reaping the processes we stop here.
        self.upgrades.clear();
        for p in self.tasks.iter_mut().filter_map(|t| t.process.as_mut()) {
            p.terminate();
        }
        let deadline = Instant::now() + self.kill_grace;
        while (!self.tasks.is_empty() || !self.graveyard.is_empty()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
            self.reap();
        }
        self.tasks.clear(); // Drop force-kills whatever is left
        self.graveyard.clear();
    }

    /// One step of the core's own loop: reap exits, then emit a fresh task
    /// snapshot (plus the watched task's screen). Call only from `core::run_loop`
    /// in production, both in process and in the daemon. Access state from the
    /// client through `drain`ed events, never through a `Task`.
    pub fn tick(&mut self) {
        self.reap();
        let now = Instant::now();
        self.refresh_binaries(now);
        // vte re-checks its ?2026 sync timeout only when bytes arrive, so a
        // child that opens BSU and stalls would freeze its view. This tick is
        // the loop's only periodic path (the idle backstop guarantees one at
        // least every 200 ms), so an expired sync flushes here, before the
        // preview resolution reads the grid, letting the same tick ship it.
        // Resolution mutates per-task hold state; all tasks use one timestamp.
        // Only the attached watch may forward clipboard stores.
        let forwarding = self.watched.filter(|_| self.watch_attached);
        let mut clipboard = None;
        let views = self
            .tasks
            .iter_mut()
            .map(|t| {
                // Skip grid operations and age calculations for a stopped task:
                // no process has run under the row.
                let (lifecycle, started_ago, quiet_ago, finished_ago) = match &t.process {
                    Some(p) => {
                        p.flush_expired_sync();
                        // Drain all tasks so stores from inactive tasks cannot be
                        // forwarded later.
                        let stores = p.drain_clipboard();
                        if forwarding == Some(t.id) {
                            clipboard = Some((t.id, stores));
                        }
                        (
                            p.lifecycle(now, IDLE_AFTER),
                            Some(now.duration_since(p.started)),
                            p.finished.is_none().then(|| p.quiet_for(now)),
                            p.finished.map(|f| now.duration_since(f)),
                        )
                    }
                    None => (Lifecycle::Stopped, None, None, None),
                };
                TaskView {
                    id: t.id,
                    command: t.command.clone(),
                    cwd: t.cwd.clone(),
                    tagged: t.tagged,
                    flagship: self.flagship == Some(t.id),
                    managed: t.harness.is_some(),
                    group: t.group.clone(),
                    name: t.name.clone(),
                    lifecycle,
                    upgrade: binary_stale(t, &self.binaries).then(|| UPGRADE_AVAILABLE.into()),
                    preview: t.resolve_preview(now),
                    started_ago,
                    quiet_ago,
                    finished_ago,
                }
            })
            .collect();
        self.events.push(Event::Tasks(views));

        if let Some((id, stores)) = clipboard {
            for (kind, text) in stores.stores {
                self.events.push(Event::ClipboardCopy { id, kind, text });
            }
            if let Some(len) = stores.oversized_len {
                self.status(format!(
                    "clipboard copy dropped: {} exceeds the {} limit",
                    crate::format::bytes(len),
                    crate::format::bytes(crate::emulator::CLIPBOARD_STORE_MAX_BYTES)
                ));
            }
        }

        if let Some(id) = self.watched
            && let Some(t) = self.tasks.iter().find(|t| t.id == id)
        {
            // Allow attach and peek on stopped tasks; send an empty screen with
            // a hidden cursor because there is no grid to display.
            let mut view = match &t.process {
                Some(p) => {
                    let (formatted, cursor, hide) = p.formatted();
                    let (wants_mouse, alt_screen, alt_scroll) = p.input_hints();
                    let sb = p.scroll_offset();
                    ScreenView {
                        id,
                        // Leave `lines` empty on the stored and candidate copies
                        // to exclude it from equality; fill only the emitted copy.
                        lines: Vec::new(),
                        formatted,
                        cursor,
                        // Hide the live cursor while displaying scrollback.
                        hide_cursor: hide || sb > 0,
                        wants_mouse,
                        alt_screen,
                        alt_scroll,
                        scrollback: sb,
                    }
                }
                None => ScreenView {
                    id,
                    lines: Vec::new(),
                    formatted: Vec::new(),
                    cursor: (0, 0),
                    hide_cursor: true,
                    wants_mouse: false,
                    alt_screen: false,
                    alt_scroll: false,
                    scrollback: 0,
                },
            };
            // Send only when rendering or input-policy state changes.
            if self.last_screen.as_ref() != Some(&view) {
                self.last_screen = Some(view.clone());
                view.lines = t
                    .process
                    .as_ref()
                    .map_or_else(Vec::new, Process::screen_lines);
                self.events.push(Event::Screen(view));
            }
        }

        self.maybe_write_recovery(now);
    }

    /// After `binary_refresh`, rebuild `binaries` from agents with live managed runs.
    /// Skip lookups for literal commands and agents with only finished or stopped runs.
    fn refresh_binaries(&mut self, now: Instant) {
        if self
            .binaries_at
            .is_some_and(|at| now.duration_since(at) < self.binary_refresh)
        {
            return;
        }
        self.binaries_at = Some(now);
        let live: std::collections::BTreeSet<&'static str> = self
            .tasks
            .iter()
            .filter(|t| t.process.as_ref().is_some_and(|p| p.finished.is_none()))
            .filter_map(|t| t.harness.map(|h| h.shape().0))
            .collect();
        self.binaries.clear();
        for agent in live {
            self.resolve_binary(agent);
        }
    }

    /// Resolve `agent` on the launch context's `PATH` as for a rerun. Record the file's
    /// identity in `binaries`. Store and return `None` if we have no launch context,
    /// cannot find the executable, or cannot stat it.
    fn resolve_binary(&mut self, agent: &'static str) -> Option<BinaryIdentity> {
        let current = self
            .launch
            .as_ref()
            .and_then(|c| locate_agent(agent, c))
            .and_then(|b| BinaryIdentity::of(&b));
        self.binaries.insert(agent, current.clone());
        current
    }

    /// Run a due debounce or cadence pass. Skip empty or unchanged recipes and
    /// report at most one consecutive write-failure notice.
    fn maybe_write_recovery(&mut self, now: Instant) {
        if !self.recovery.enabled {
            return;
        }
        let debounce_due = self
            .recovery
            .last_mutation
            .is_some_and(|t| now.duration_since(t) >= self.recovery.debounce);
        let cadence_due = now.duration_since(self.recovery.last_cadence) >= self.recovery.cadence;
        if !(debounce_due || cadence_due) {
            return;
        }
        if cadence_due {
            self.recovery.last_cadence = now;
        }
        // Clear the pending mutation before an early return or snapshot write.
        self.recovery.last_mutation = None;
        // Do not replace an existing snapshot with an empty recipe.
        if self.tasks.is_empty() {
            return;
        }
        // Skip this pass without a config root.
        let Some(root) = self.sessions_root() else {
            return;
        };
        let cfg = self.session_config();
        // Exclude the timestamped label from content comparison.
        let hash = fnv1a_hex(session::fingerprint_json(&cfg).as_bytes());
        // Deduplication is scoped to the current root and requires the snapshot
        // to remain on disk, so a removed snapshot is recreated on a due pass.
        // A reconnect can change the sessions root, so include it in the match.
        if self
            .recovery
            .last_written
            .as_ref()
            .is_some_and(|(r, dest, h)| *r == root && *h == hash && std::fs::metadata(dest).is_ok())
        {
            return;
        }
        let label = session::recovery_label(std::time::SystemTime::now());
        match session::save_recovery_in(
            &session::recovery_dir(&root),
            &self.recovery.stem,
            &label,
            &cfg,
        ) {
            Ok(dest) => {
                self.recovery.last_written = Some((root, dest, hash));
                self.recovery.failing = false;
            }
            Err(e) => {
                // Keep retrying on cadence passes, but report only the first
                // consecutive failure.
                if !self.recovery.failing {
                    self.recovery.failing = true;
                    self.status(format!("recovery snapshot failed: {e}"));
                }
            }
        }
    }

    /// Run recovery maintenance between clients without queuing task or screen
    /// snapshots. Debounce and cadence checks bound the write rate.
    pub fn recovery_maintenance(&mut self) {
        self.maybe_write_recovery(Instant::now());
    }

    /// Hand the client every event queued since the last drain.
    pub fn drain(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    // --- internals ------------------------------------------------------------

    /// Queue a one-line notice for the client's status line.
    fn status(&mut self, msg: impl Into<String>) {
        self.events.push(Event::Status(msg.into()));
    }

    /// Run `f` against task `id`; ignore an unknown id.
    fn with_task(&mut self, id: u64, f: impl FnOnce(&mut Task)) {
        if let Some(t) = self.by_id_mut(id) {
            f(t);
        }
    }

    /// Terminate a displaced run, unlink its capture, and retain it for
    /// escalation and reaping.
    fn retire(&mut self, mut p: Process) {
        p.terminate();
        if let Some(cap) = &p.capture_file {
            let _ = std::fs::remove_file(cap);
        }
        self.graveyard.push(p);
    }

    /// Route one input send to task `id`'s run, reporting a bounded-queue refusal.
    /// Silently discard input to stopped tasks and force-killed runs.
    fn deliver(
        &mut self,
        id: u64,
        what: &str,
        f: impl FnOnce(&Process) -> Result<(), WriteRefused>,
    ) {
        if let Some(r) = self
            .by_id_mut(id)
            .and_then(|t| t.process.as_ref())
            .and_then(|p| f(p).err())
        {
            self.status(format!(
                "task {id} is not reading input; dropped {} {what}",
                crate::format::bytes(r.len)
            ));
        }
    }

    fn index_of(&self, id: u64) -> Option<usize> {
        self.tasks.iter().position(|t| t.id == id)
    }

    fn by_id_mut(&mut self, id: u64) -> Option<&mut Task> {
        self.tasks.iter_mut().find(|t| t.id == id)
    }

    /// Return the launch context, or report that spawning is unavailable.
    fn launch_or_refuse(&mut self) -> Option<LaunchContext> {
        if self.launch.is_none() {
            self.status(NO_LAUNCH_CONTEXT);
        }
        self.launch.clone()
    }

    /// Path-valued env override from the installed launch context; `None`
    /// when no context is installed, or the key is absent or empty. An empty
    /// `FLEETCOM_RUNTIME_DIR` is refused in the client before it connects, so only
    /// other keys arrive empty.
    fn launch_env_path(&self, key: &str) -> Option<PathBuf> {
        let ctx = self.launch.as_ref()?;
        env_get(&ctx.env, key).and_then(path::from_env_value)
    }

    /// Install capture assets for the current launch context. Resolve a relative
    /// `FLEETCOM_RUNTIME_DIR` against this process's working directory. Without an
    /// override, partition the platform root by session directory. Cache assets by
    /// canonical root. Return `None` on failure so we can refuse the managed launch.
    fn ensure_capture_assets(&mut self) -> Option<&assets::CaptureAssets> {
        let root = self.launch_env_path(FLEETCOM_RUNTIME_DIR).or_else(|| {
            assets::runtime_root().map(|base| {
                let key = self
                    .sessions_root()
                    .map(PathBuf::into_os_string)
                    .unwrap_or_default();
                base.join(fnv1a_hex(key.as_encoded_bytes()))
            })
        })?;
        // Resolve paths here because we launch agents in the task's directory.
        // With Claude and agy, we get an immediate exit on a missing settings file.
        let root = std::path::absolute(root).ok()?;
        if let Ok(key) = std::fs::canonicalize(&root)
            && self.capture.contains_key(&key)
        {
            return self.capture.get(&key);
        }
        let installed = assets::CaptureAssets::install(&root, std::process::id()).ok()?;
        // Call `install` first so `root` exists, then canonicalize it before caching.
        // On macOS, use `/private/tmp` for `/tmp`; later lookups must use the same key
        // or the daemon will reinstall the assets.
        let key = std::fs::canonicalize(&root).unwrap_or(root);
        Some(self.capture.entry(key).or_insert(installed))
    }

    /// Spawn a literal command, managed agent, rerun, or session entry. Retain the typed
    /// text or managed program word in `command` for display and persistence. Pass literal
    /// text to the shell unchanged. Instrument only managed launches. Return the task
    /// and any notice about reduced instrumentation.
    fn spawn_task(
        &mut self,
        id: u64,
        run: u32,
        launch: &Launch,
        cwd: &Path,
        env: &[(OsString, OsString)],
    ) -> io::Result<(Task, Option<String>)> {
        let mut env = std::borrow::Cow::Borrowed(env);
        let mut meta = None;
        let mut notice = None;
        let (command, exec) = match launch {
            Launch::Literal(text) => (*text, Exec::Literal),
            Launch::Managed(m) => {
                // Require the overlay to retain process ownership. Without the embedded
                // override, codex would use its shared server outside fleetcom supervision.
                // Refuse the launch if the assets cannot be installed.
                let Some(paths) = self.ensure_capture_assets().map(|a| a.paths_for(id, run)) else {
                    return Err(io::Error::other(
                        "capture assets unavailable; a managed launch needs them",
                    ));
                };
                let home = harness_home(&env, m.agent);
                // Mint an ID only for fresh conversations; reuse the specified ID on
                // resume.
                let fresh = match m.intent {
                    Intent::Fresh => harness::uuid_v4(),
                    Intent::Resume(_) => None,
                };
                let plan = harness::plan(
                    m.agent,
                    &m.intent,
                    fresh.as_deref(),
                    &paths,
                    home.as_deref(),
                );
                env.to_mut().extend(plan.env);
                notice = plan.notice;
                // Record the file's identity before exec so we can compare it with
                // the executable we would use for a rerun.
                let binary = BinaryIdentity::of(&m.binary);
                let resumed = matches!(m.intent, Intent::Resume(_));
                meta = Some((
                    m.agent,
                    home,
                    paths.capture_file,
                    plan.resume_id,
                    binary,
                    resumed,
                ));
                (
                    m.agent.shape().0,
                    Exec::Managed {
                        binary: m.binary.clone(),
                        args: plan.args,
                    },
                )
            }
        };
        let mut task = Task::spawn(
            id,
            command,
            exec,
            cwd,
            self.rows,
            self.cols,
            self.scrollback,
            &env,
            &self.waker,
        )?;
        if let Some((h, home, capture_file, resume_id, binary, resumed)) = meta {
            task.harness = Some(h);
            task.resume_id = resume_id;
            // Cache the identity from the launch lookup. If we just started a new
            // binary, comparing against the old cache would mark it stale until the
            // next refresh.
            self.binaries.insert(h.shape().0, binary.clone());
            if let Some(p) = &mut task.process {
                // Use the launch-time configuration for registry reads.
                p.harness_home = home;
                p.capture_file = Some(capture_file);
                p.binary = binary;
                p.conversation = resumed;
            }
        }
        task.run = run;
        // Return the notice for inclusion in the load summary. A separate status queued
        // here would be overwritten by that summary in the same client poll.
        Ok((task, notice))
    }

    /// Spawn under the next id, normalize labels, and return the id with any launch notice.
    /// Enforce the task ceiling and report failures and notices at the call site, according
    /// to whether this is a direct spawn or session load.
    fn admit(
        &mut self,
        launch: &Launch,
        cwd: &Path,
        env: &[(OsString, OsString)],
        group: Option<String>,
        name: Option<String>,
    ) -> io::Result<(u64, Option<String>)> {
        let id = self.next_id;
        let (task, notice) = self.spawn_task(id, 0, launch, cwd, env)?;
        self.enroll(task, group, name);
        Ok((id, notice))
    }

    /// Append `task`, built under `next_id`, with its labels normalized.
    /// Increment the ID counter only here.
    fn enroll(&mut self, mut task: Task, group: Option<String>, name: Option<String>) {
        debug_assert_eq!(task.id, self.next_id, "task built under a stale id");
        task.group = normalize_group(group);
        task.name = normalize_label(name);
        self.next_id += 1;
        self.tasks.push(task);
    }

    /// Report an interactive spawn: send its notice, then acknowledge the new row for
    /// selection. On failure, report the error.
    fn report_spawn(&mut self, admitted: io::Result<(u64, Option<String>)>) {
        match admitted {
            Ok((id, notice)) => {
                if let Some(notice) = notice {
                    self.status(format!("task {id}: {notice}"));
                }
                // Send the acknowledgement before the next `Tasks` snapshot containing this
                // id.
                self.events.push(Event::Spawned { id });
            }
            Err(e) => self.status(format!("spawn failed: {e}")),
        }
    }

    /// Check the task ceiling and report when no more tasks can be admitted.
    fn below_task_ceiling(&mut self) -> bool {
        if self.tasks.len() >= self.max_tasks {
            self.status(format!(
                "task limit reached ({}), not spawning",
                self.max_tasks
            ));
            return false;
        }
        true
    }

    fn spawn(&mut self, command: &str, cwd: &Path, group: Option<String>) {
        if command.len() > MAX_COMMAND_LEN {
            self.status(format!(
                "command too long ({} bytes, limit {}), not spawning",
                command.len(),
                crate::format::bytes(MAX_COMMAND_LEN)
            ));
            return;
        }
        if !self.below_task_ceiling() {
            return;
        }
        let Some(launch) = self.launch_or_refuse() else {
            return;
        };
        let admitted = self.admit(&Launch::Literal(command), cwd, &launch.env, group, None);
        self.report_spawn(admitted);
    }

    /// Launch registered `agent` as a managed task with a fresh conversation. Resolve the
    /// binary on the launch context's current `PATH`; do not accept a path from the client.
    /// Refuse to spawn when no binary is found.
    fn spawn_agent(&mut self, agent: &str, cwd: &Path, group: Option<String>) {
        if !self.below_task_ceiling() {
            return;
        }
        let Some(launch) = self.launch_or_refuse() else {
            return;
        };
        let managed = match resolve_agent(agent, &launch, None) {
            Ok(m) => m,
            Err(why) => return self.status(format!("{why}, not spawning")),
        };
        let admitted = self.admit(&Launch::Managed(managed), cwd, &launch.env, group, None);
        self.report_spawn(admitted);
    }

    /// Rerun a finished or stopped task in place, preserving its ID, tag, group, and
    /// name. For literal tasks, rerun the exact text. For managed tasks, resolve the
    /// binary on the current `PATH` and try to resume with the ID from
    /// [`Task::current_resume_id`]. Start fresh if we have no ID or decide to discard
    /// it (see [`Task::nothing_to_resume`]).
    fn rerun(&mut self, id: u64) {
        let Some(i) = self.index_of(id) else {
            self.status(format!("rerun failed: no task {id}"));
            return;
        };
        if let Some(p) = &mut self.tasks[i].process {
            // A task can exit between the last reap tick and this request.
            let _ = p.poll_exit();
            if p.finished.is_none() {
                self.status("rerun failed: task is still running");
                return;
            }
        }
        // Exit may have been latched just above, between ticks. Clear the mark
        // before reusing the id for a live replacement. At the next tick, the
        // replacement would be live and the mark would be retained.
        if self.flagship == Some(id) {
            self.flagship = None;
        }
        let binary = self.tasks[i]
            .harness
            .and_then(|h| self.resolve_binary(h.shape().0));
        // Read the resume ID before retiring the old run and unlinking its capture file.
        let t = &self.tasks[i];
        let known = t.current_resume_id();
        let home = self
            .launch
            .as_ref()
            .zip(t.harness)
            .and_then(|(launch, h)| harness_home(&launch.env, h));
        let (discarded, resume) = match known {
            Some(session) if t.nothing_to_resume(&session, home.as_deref(), binary.as_ref()) => {
                (Some(session), None)
            }
            known => (None, known),
        };
        let notice = discarded.map(|session| format!("{STARTED_FRESH} {session}"));
        match self.relaunch(i, resume).map(|n| n.or(notice)) {
            Ok(Some(notice)) => self.status(format!("task {id}: {notice}")),
            Ok(None) => {}
            Err(RelaunchError::NoLaunchContext) => self.status(NO_LAUNCH_CONTEXT),
            Err(RelaunchError::Resolve(why)) => self.status(format!("{why}, not spawning")),
            Err(RelaunchError::Spawn(e)) => self.status(format!("spawn failed: {e}")),
        }
    }

    /// Start a new run of task `i` in place of its finished or absent one, preserving the
    /// row's ID, tag, group, name, and flagship mark. Resolve a managed task's binary on
    /// the current `PATH` and resume `resume`, or start fresh for `None`. For a
    /// literal task, rerun the exact command. Retire the old run only after spawning
    /// the replacement. Return the cause on failure or any reduced-instrumentation
    /// notice on success.
    fn relaunch(
        &mut self,
        i: usize,
        resume: Option<String>,
    ) -> Result<Option<String>, RelaunchError> {
        let launch = self.launch.clone().ok_or(RelaunchError::NoLaunchContext)?;
        let (id, cwd) = (self.tasks[i].id, self.tasks[i].cwd.clone());
        // Only managed tasks have a harness; use it to distinguish the launch mode.
        let command;
        let relaunch = match self.tasks[i].harness {
            Some(agent) => Launch::Managed(
                resolve_agent(agent.shape().0, &launch, resume).map_err(RelaunchError::Resolve)?,
            ),
            None => {
                command = self.tasks[i].command.clone();
                Launch::Literal(&command)
            }
        };
        // Use a distinct run number to isolate the replacement's capture file.
        let run = self.tasks[i].run + 1;
        let (fresh, notice) = self
            .spawn_task(id, run, &relaunch, &cwd, &launch.env)
            .map_err(RelaunchError::Spawn)?;
        // Preserve row identity by copying only the harness, run number, planned
        // resume ID, and process. A stopped task has no old process to retire.
        let Task {
            harness,
            run,
            resume_id,
            process,
            ..
        } = fresh;
        let t = &mut self.tasks[i];
        t.harness = harness;
        t.run = run;
        t.resume_id = resume_id;
        let old = std::mem::replace(&mut t.process, process);
        if let Some(old) = old {
            self.retire(old);
        }
        // Reset the fingerprint for the replacement task's screen.
        if self.watched == Some(id) {
            self.last_screen = None;
        }
        Ok(notice)
    }

    /// Queue a relaunch on the current binary for a stale managed agent at rest.
    /// Determine the conversation and recheck staleness before terminating the agent,
    /// then relaunch when we latch its exit in `reap`. Refuse if we cannot confirm
    /// staleness, if the agent is working or blocked, or if we know of a conversation
    /// but have no ID for it. The user can still force a restart with `X` then `r`.
    fn upgrade(&mut self, id: u64) {
        let Some(i) = self.index_of(id) else {
            return self.status(NO_UPGRADE);
        };
        if let Some(p) = &mut self.tasks[i].process
            && p.finished.is_none()
        {
            // The agent can exit between the last reap and this request. If we latch
            // the exit here, schedule recovery here too because reap will see it as
            // already finished.
            let _ = p.poll_exit();
            if p.finished.is_some() {
                self.recovery.last_mutation = Some(Instant::now());
            }
        }
        let t = &self.tasks[i];
        let (Some(h), Some(p)) = (t.harness, &t.process) else {
            return self.status(NO_UPGRADE);
        };
        // Acknowledge a repeat before checking eligibility. While waiting to relaunch,
        // we might otherwise refuse because we latched the exit or because the agent
        // left a working status at SIGTERM.
        if self.upgrades.get(&id).is_some_and(|u| u.run == t.run) {
            return self.status("upgrade already in progress");
        }
        // Refuse during user-initiated termination so we honor the stop.
        if !binary_stale(t, &self.binaries) || p.terminating() {
            return self.status(NO_UPGRADE);
        }
        let agent = h.shape().0;
        if let Some(state) = p.busy() {
            return self.status(format!("{agent} is {state} · upgrade when it's idle"));
        }
        let resume = if t.has_conversation() {
            match t.current_resume_id() {
                Some(session) => Some(session),
                None => return self.status(format!("{agent} has no session ID · use X then r")),
            }
        } else {
            None
        };
        let (run, launched) = (t.run, p.binary.clone());
        // Look up the replacement again before sending SIGTERM. The user or installer
        // may have removed it since the last refresh, leaving nothing to relaunch.
        let current = self.resolve_binary(agent);
        if current.is_none() || current == launched {
            return self.status(NO_UPGRADE);
        }
        // Save the chosen ID on the task before SIGTERM. Claude deletes its registry
        // record on exit, and we discard pending upgrades on `X` or shutdown. Keep the
        // ID for recovery snapshots and reruns even if we cancel or fail to relaunch.
        // Prefer the capture when reading an ID, as we did when choosing it here.
        // If we intend to start fresh, keep any existing ID until we relaunch.
        if let Some(session) = &resume {
            self.tasks[i].resume_id = Some(session.clone());
        }
        self.upgrades.insert(id, PendingUpgrade { run, resume });
        if let Some(p) = &mut self.tasks[i].process {
            p.terminate();
        }
    }

    /// Relaunch after latching the old process's exit, even if the agent exited on its
    /// own. The user already asked to replace that stale agent at rest. Discard
    /// upgrades for removed or rerun tasks. On failure, keep the finished row for
    /// the user to retry with `r`.
    fn finish_upgrades(&mut self) {
        let tasks = &self.tasks;
        self.upgrades
            .retain(|&id, u| tasks.iter().any(|t| t.id == id && t.run == u.run));
        let exited: Vec<u64> = self
            .upgrades
            .keys()
            .copied()
            .filter(|&id| {
                self.tasks
                    .iter()
                    .any(|t| t.id == id && t.process.as_ref().is_some_and(|p| p.finished.is_some()))
            })
            .collect();
        for id in exited {
            let (Some(u), Some(i)) = (self.upgrades.remove(&id), self.index_of(id)) else {
                continue;
            };
            let agent = self.tasks[i].harness.map_or("task", |h| h.shape().0);
            match self.relaunch(i, u.resume) {
                Ok(None) => self.status(format!("upgraded {agent}")),
                Ok(Some(notice)) => self.status(format!("upgraded {agent}; {notice}")),
                // We saved the chosen ID on the row before termination so the user
                // can retry with `r`.
                Err(e) => self.status(format!("upgrade failed: {e}")),
            }
        }
    }

    /// Build `{dir: [entries]}` in spawn order, preserving groups, names, tags, and the
    /// flagship mark. Save managed tasks as agent words with the best-known session IDs;
    /// save literals as their exact text. Mark a task with no live process, exited or
    /// never started, as stopped; on load, restore its row without starting a process.
    fn session_config(&self) -> SessionConfig {
        // `admit` appends monotonic IDs; `rerun` preserves both index and ID;
        // removal preserves relative order.
        debug_assert!(
            self.tasks.is_sorted_by_key(|t| t.id),
            "task set left id order"
        );
        let mut cfg = SessionConfig::new();
        for t in &self.tasks {
            let kind = match t.harness {
                Some(h) => EntryKind::Managed {
                    agent: h.shape().0.to_string(),
                    resume: t.current_resume_id(),
                },
                None => EntryKind::Literal(t.command.clone()),
            };
            cfg.entry(path::abbreviate(&t.cwd))
                .or_default()
                .push(SessionEntry {
                    kind,
                    group: t.group.clone(),
                    name: t.name.clone(),
                    tagged: t.tagged,
                    flagship: self.flagship == Some(t.id),
                    stopped: t.process.as_ref().is_none_or(|p| p.finished.is_some()),
                });
        }
        cfg
    }

    /// Session-recipe root for this connection: a nonempty `FLEETCOM_CONFIG_DIR` from
    /// the installed launch context's env, else this process's [`session::sessions_dir`].
    /// Prefer the launch context because the daemon's own env is frozen from whichever
    /// client first autostarted it, so save, load, and list must all read the
    /// *connecting* client's override. A client whose `HOME` alone differs still falls
    /// to the daemon's `dirs::config_dir()`: resolving `dirs` against a foreign env
    /// would mean reimplementing it, and `FLEETCOM_CONFIG_DIR` is the supported
    /// override.
    fn sessions_root(&self) -> Option<PathBuf> {
        session::sessions_dir(self.launch_env_path(session::FLEETCOM_CONFIG_DIR))
    }

    fn save_session(&mut self, name: &str) {
        let cfg = self.session_config();
        let count: usize = cfg.values().map(Vec::len).sum();
        let status = match self
            .sessions_root()
            .map(|root| session::save_in(&root, name, &cfg))
        {
            Some(Ok(_)) => format!("saved '{name}': {count} command(s)"),
            Some(Err(e)) => format!("save failed: {e}"),
            None => "save failed: no config directory available".to_string(),
        };
        self.status(status);
    }

    /// List named sessions and recovery snapshots from the connection's
    /// session root.
    fn list_sessions(&mut self) {
        let (names, recovery) = self
            .sessions_root()
            .map(|root| {
                (
                    session::list_in(&root),
                    session::list_recovery_in(&session::recovery_dir(&root)),
                )
            })
            .unwrap_or_default();
        self.events.push(Event::Sessions { names, recovery });
    }

    /// Spawn each recipe entry in its existing directory; skip missing directories. Resolve
    /// managed binaries as on the Agent page. Record a missing binary as a failed entry
    /// with a diagnostic, then continue loading. Restore a stopped entry as a row with no
    /// process; defer managed binary lookup until `rerun`, using the `PATH` of that
    /// moment. Restore each admitted entry's tag. Preserve the current tasks and
    /// their marks: restore a stored flagship only when no live task is marked, and
    /// never on a stopped entry, which has no process to mark. Return the outcome for
    /// one summary line, or `None` after reporting a missing launch context.
    fn materialize(&mut self, cfg: &SessionConfig) -> Option<LoadOutcome> {
        let launch = self.launch_or_refuse()?;
        let mut out = LoadOutcome::default();
        for (dir, entries) in cfg {
            let resolved = path::resolve(&launch.cwd, dir);
            if !resolved.is_dir() {
                out.skipped += entries.len();
                continue;
            }
            for entry in entries {
                if self.tasks.len() >= self.max_tasks {
                    out.skipped += 1;
                    continue;
                }
                if let EntryKind::Literal(text) = &entry.kind
                    && text.len() > MAX_COMMAND_LEN
                {
                    out.skipped += 1;
                    continue;
                }
                if entry.stopped {
                    let (command, harness, resume) = match &entry.kind {
                        EntryKind::Literal(text) => (text.clone(), None, None),
                        EntryKind::Managed { agent, resume } => match harness::registered(agent) {
                            Some(h) => (h.shape().0.to_string(), Some(h), resume.clone()),
                            None => {
                                out.failed += 1;
                                out.notes.push(format!("no agent named {agent:?}"));
                                continue;
                            }
                        },
                    };
                    let mut task =
                        Task::stopped(self.next_id, command, resolved.clone(), harness, resume);
                    task.tagged = entry.tagged;
                    self.enroll(task, entry.group.clone(), entry.name.clone());
                    out.stopped += 1;
                    continue;
                }
                let kind = match &entry.kind {
                    EntryKind::Literal(text) => Launch::Literal(text),
                    EntryKind::Managed { agent, resume } => {
                        match resolve_agent(agent, &launch, resume.clone()) {
                            Ok(m) => Launch::Managed(m),
                            Err(why) => {
                                out.failed += 1;
                                out.notes.push(why);
                                continue;
                            }
                        }
                    }
                };
                // `admit` normalizes the persisted labels before assignment.
                match self.admit(
                    &kind,
                    &resolved,
                    &launch.env,
                    entry.group.clone(),
                    entry.name.clone(),
                ) {
                    Ok((id, notice)) => {
                        out.spawned += 1;
                        out.notes.extend(notice);
                        if entry.tagged {
                            self.with_task(id, |t| t.tagged = true);
                        }
                        // Ignore a removed flagship's ID before the next reap. Preserve
                        // the current mark only for a live holder.
                        if entry.flagship && self.flagship_holder().is_none() {
                            self.flagship = Some(id);
                        }
                    }
                    // Track spawn failures separately from skipped entries.
                    Err(e) => {
                        out.failed += 1;
                        out.notes.push(format!("spawn failed: {e}"));
                    }
                }
            }
        }
        Some(out)
    }

    /// Run a config loader against the sessions root, prefixing errors with
    /// `subject`.
    fn load_config(
        &mut self,
        subject: &str,
        load: impl FnOnce(&Path) -> io::Result<SessionConfig>,
    ) -> Option<SessionConfig> {
        let Some(root) = self.sessions_root() else {
            self.status("load failed: no config directory available");
            return None;
        };
        match load(&root) {
            Ok(c) => Some(c),
            // Preserve load errors; only a missing file maps to "not found".
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.status(format!("{subject} not found"));
                None
            }
            Err(e) => {
                self.status(format!("{subject} failed to load: {e}"));
                None
            }
        }
    }

    /// Spawn every command in the named session via `materialize`.
    fn load_session(&mut self, name: &str) {
        let Some(cfg) = self.load_config(&format!("session '{name}'"), |root| {
            session::load_in(root, name)
        }) else {
            return;
        };
        let Some(out) = self.materialize(&cfg) else {
            return;
        };
        // Report zero tasks only for an empty recipe.
        let mut parts = Vec::new();
        if out.spawned > 0 || (out.stopped == 0 && out.skipped == 0 && out.failed == 0) {
            parts.push(format!("{} task(s)", out.spawned));
        }
        parts.extend(out.clauses());
        let msg = format!("loaded '{name}': {}", parts.join(", "));
        self.status(out.annotate(msg));
    }

    /// Load a recovery snapshot by stem and suggest saving it as a named session.
    fn load_recovery(&mut self, stem: &str) {
        let Some(cfg) = self.load_config(&format!("recovery snapshot '{stem}'"), |root| {
            session::load_recovery_in(&session::recovery_dir(root), stem)
        }) else {
            return;
        };
        let Some(out) = self.materialize(&cfg) else {
            return;
        };
        // Append optional clauses to the fixed message prefix.
        let mut msg = String::from("loaded recovery snapshot; save to name it");
        for clause in out.clauses() {
            let _ = write!(msg, ", {clause}");
        }
        self.status(out.annotate(msg));
    }
}

#[cfg(test)]
#[path = "supervisor_tests.rs"]
mod tests;
