//! PTY-backed task ownership and process-group teardown.

use std::{
    ffi::OsString,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

use alacritty_terminal::sync::FairMutex;
use nix::{
    errno::Errno,
    sys::signal::{Signal, kill, killpg},
    unistd::Pid,
};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use rustix::process::{WaitId, WaitIdOptions, waitid};

use crate::{
    core::{Wake, Waker},
    emulator::{ClipboardStores, Emulator},
    input,
    preview::{PreviewState, ScreenFacts},
    protocol::{Key, Lifecycle, Mods, MouseKind, Preview, ScrollAction, env_get},
    terminal::program_status::State,
};

/// Maximum bytes admitted to one task's writer queue but not yet written to the
/// PTY. This admits one maximum-size paste with headroom while bounding queued
/// input when a child stops reading.
const MAX_PENDING_WRITE: usize = 16 * 1024 * 1024;

/// Quiet period after which a live task is idle, and after which its next
/// output starts a new stretch.
const IDLE_AFTER: Duration = Duration::from_secs(10);

/// How long after a resize the output of an idle task counts as a redraw: more
/// than twice the slowest one measured. On a heavily loaded machine the last
/// byte came 0.39 s after the resize for claude 2.1.358, 0.19 s for codex
/// 0.180.0, and 0.13 s with 14 agents resized at once (2026-12-31).
const REDRAW_WINDOW: Duration = Duration::from_secs(1);

/// When a live run produced output, less the redraws our own resizes caused while
/// it was idle. Decide the Active/Idle edge and both live ages from this record
/// alone.
#[derive(Clone, Copy)]
struct Activity {
    /// Start of the latest stretch of output: launch, or the first output after
    /// more than `IDLE_AFTER` without any.
    stretch_start: Instant,
    /// The last output, or launch before there is any.
    last_output: Instant,
    /// The last instant at which output cannot wake an idle task; `None` before
    /// the first resize.
    redraw_until: Option<Instant>,
}

impl Activity {
    /// Start the record of a run launched at `now`.
    fn new(now: Instant) -> Self {
        Self {
            stretch_start: now,
            last_output: now,
            redraw_until: None,
        }
    }

    /// Record output at `now`. A redraw does not wake an idle task or restart its
    /// idle age.
    ///
    /// Record a redraw like any output while the task is not idle: we cannot tell
    /// it from work, and ignoring work would end a stretch that never paused. A
    /// task that went quiet less than `IDLE_AFTER` before a resize therefore stays
    /// Active longer, and its idle age is measured from the redraw. That is short
    /// by up to `IDLE_AFTER` for one resize, plus the length of a drag.
    fn output(&mut self, now: Instant) {
        if self.idle(now) {
            if self.redraw_until.is_some_and(|end| now <= end) {
                return;
            }
            self.stretch_start = now;
        }
        self.last_output = now;
    }

    /// Open the redraw window for a resize at `now`. An open window is extended.
    fn resized(&mut self, now: Instant) {
        self.redraw_until = Some(now + REDRAW_WINDOW);
    }

    /// Whether more than `IDLE_AFTER` has passed without output.
    fn idle(&self, now: Instant) -> bool {
        self.quiet_for(now) > IDLE_AFTER
    }

    /// Time since the latest stretch of output began.
    fn active_for(&self, now: Instant) -> Duration {
        now.duration_since(self.stretch_start)
    }

    /// Time since the last output.
    fn quiet_for(&self, now: Instant) -> Duration {
        now.duration_since(self.last_output)
    }
}

/// A run's lifecycle and ages at one instant, as sent in a `TaskView`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    pub lifecycle: Lifecycle,
    /// Time since the latest stretch of output began; `Some` only while live.
    pub active_ago: Option<Duration>,
    /// Time since the last output, or since launch before there is any; `Some`
    /// only while live.
    pub quiet_ago: Option<Duration>,
    /// Time since the exit latched; `Some` only once finished.
    pub finished_ago: Option<Duration>,
}

/// A whole-message refusal from the bounded writer queue.
#[derive(Debug)]
pub struct WriteRefused {
    /// Size of the refused message, for the client-facing notice.
    pub len: usize,
}

/// Return true only when signal 0 reports `ESRCH`. `EPERM` remains potentially
/// live so callers do not delete another owner's files.
pub fn pid_is_dead(pid: i32) -> bool {
    matches!(kill(Pid::from_raw(pid), None), Err(Errno::ESRCH))
}

/// Parse a positive decimal PID containing only ASCII digits. Reject signs,
/// whitespace, and zero; `kill(0, ...)` targets a process group.
pub fn positive_pid(field: &str) -> Option<i32> {
    if !field.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    field.parse::<i32>().ok().filter(|p| *p > 0)
}

/// A dashboard row's identity and optional [`Process`] for its current run.
/// On rerun, preserve the row's identity and replace `process` as a unit:
/// the PTY, preview state, and exit latch all belong to one launch.
pub struct Task {
    pub id: u64,
    pub command: String,
    /// Working directory the command was launched in: the grouping key for
    /// "by dir" mode and the label shown when it differs from the default.
    pub cwd: PathBuf,
    pub tagged: bool,
    /// Dashboard group stored with the task; `None` means unassigned.
    pub group: Option<String>,
    /// Custom display name; `None` means unnamed.
    pub name: Option<String>,
    /// Harness for a managed task's session-ID reads. Build argv through this
    /// harness on launch and rerun, with no intervening shell. For literal tasks,
    /// use `None`: never read a harness channel or edit their command text.
    pub harness: Option<&'static dyn crate::harness::Harness>,
    /// Display-only summary adapter selected from the command's first word,
    /// for literal and managed tasks alike.
    pub summary_adapter: Option<&'static dyn crate::preview::SummaryAdapter>,
    /// Run number used to give each rerun a distinct capture path.
    pub run: u32,
    /// Session ID pinned or resumed at spawn. Prefer a captured ID or matching live
    /// registry ID when available.
    pub resume_id: Option<String>,
    /// The current run, or `None` for a stopped task: restored from a session
    /// file without starting a process. Press `r` to start it.
    /// Keep the kill backstop in `Process::drop`, with no `Drop` on `Task`,
    /// so the run can be moved out and retired independently of the row.
    pub process: Option<Process>,
}

/// One run of a task: the PTY, writer queue, reader thread, emulator, the
/// harness paths resolved at launch, preview state, and exit bookkeeping for a
/// single process group. On drop, send SIGKILL to the group and attempt to reap
/// the leader, regardless of how the run left scope.
pub struct Process {
    /// Keep the PTY master open for `resize` (`TIOCSWINSZ`). Split the reader and
    /// writer handles from it at spawn.
    master: Box<dyn MasterPty + Send>,
    /// Sender for the detached PTY writer worker. `None` after `force_kill`. Queue
    /// writes to avoid blocking the core thread on PTY I/O.
    input_tx: Option<Sender<Vec<u8>>>,
    /// Bytes admitted to the writer queue but not yet fully written. Two
    /// admitters: the core thread (`queue_write`, client input) and the reader
    /// thread (`forward_probe_replies`, probe replies of a few bytes each).
    /// A race can exceed the 16 MiB cap by at most one small probe reply. The
    /// worker subtracts every received message, written or not; see
    /// [`drain_writes`].
    pending_write: Arc<AtomicUsize>,
    /// Session-leader PID, also used as the process-group ID.
    pid: Option<u32>,
    /// Share the emulator between the PTY reader, which writes process bytes,
    /// and the UI, which renders previews. Use fair locking so repeated parser
    /// writes do not starve snapshot reads. `FairMutex` does not poison, so
    /// later accesses can inspect the state a panicking operation left behind.
    parser: Arc<FairMutex<Emulator>>,
    /// Written by the PTY reader on output and by `resize`; read for each snapshot.
    activity: Arc<Mutex<Activity>>,
    handle: Option<JoinHandle<()>>,
    /// Harness home resolved from this run's launch environment.
    pub harness_home: Option<PathBuf>,
    /// Capture path allocated for this run.
    pub capture_file: Option<PathBuf>,
    /// Identity of the executable at launch. Use `None` for a literal run or if we
    /// could not identify the file. Report staleness only with a known identity.
    pub binary: Option<crate::harness::BinaryIdentity>,
    /// Dashboard-preview resolution state for this run. Reset on rerun by
    /// replacing the whole `Process`.
    preview: PreviewState,
    /// Whether we launched the agent to resume a conversation or resolved a working
    /// preview (`●`) at least once. This includes turns inferred from the screen.
    /// For turns observed independently of preview resolution, see
    /// [`Process::has_conversation`].
    pub conversation: bool,
    /// Wall-clock spawn time used to validate the Claude PID registry record.
    pub spawned_at: SystemTime,
    exit_code: Option<i32>,
    pub finished: Option<Instant>,
    /// When SIGTERM was sent (`terminate`): the start of the grace window the
    /// supervisor measures before escalating to SIGKILL.
    term_sent: Option<Instant>,
    /// Whether the group has received the one SIGKILL escalation.
    kill_sent: bool,
    /// Whether the leader has been reaped; its process group must not be
    /// signalled afterward because the ID may have been reused (`terminate`
    /// and `force_kill` gate on this).
    reaped: bool,
}

/// Notify the core loop that this task's screen advanced. The slot is empty
/// between connections, and a closed channel means the loop is gone. The parser
/// already holds the bytes, so dropping a notification loses no output; a listening
/// loop can pick up the change on its next backstop tick.
fn signal(waker: &Waker) {
    if let Ok(slot) = waker.lock()
        && let Some(tx) = slot.as_ref()
    {
        let _ = tx.send(Wake::Output);
    }
}

/// Admit one whole message to a writer queue bounded by `MAX_PENDING_WRITE`,
/// or refuse it whole. The cap check and the `fetch_add` are separate
/// operations, so racing admitters can overshoot the cap by one message (see
/// `Process::pending_write`). A failed send means the worker exited; the
/// compensating `fetch_sub` removes that admission so the count never leaks.
fn admit_write(
    tx: &Sender<Vec<u8>>,
    pending: &AtomicUsize,
    msg: Vec<u8>,
) -> Result<(), WriteRefused> {
    let len = msg.len();
    if pending.load(Ordering::Acquire) + len > MAX_PENDING_WRITE {
        return Err(WriteRefused { len });
    }
    pending.fetch_add(len, Ordering::Release);
    if tx.send(msg).is_err() {
        pending.fetch_sub(len, Ordering::Release);
    }
    Ok(())
}

/// Queue allowlisted probe replies on the PTY writer worker. Replies use the
/// normal pending-byte accounting and are dropped when the queue is full.
fn forward_probe_replies(tx: &Sender<Vec<u8>>, pending: &AtomicUsize, replies: Vec<String>) {
    for reply in replies {
        // Drop-when-full: a refused probe reply is not worth a notice.
        let _ = admit_write(tx, pending, reply.into_bytes());
    }
}

/// Write queued messages until the first write error, then discard messages
/// until all senders close. Every received message is removed from `pending`.
fn drain_writes(input_rx: Receiver<Vec<u8>>, mut writer: impl Write, pending: &AtomicUsize) {
    let mut dead = false;
    while let Ok(msg) = input_rx.recv() {
        if !dead {
            dead = writer
                .write_all(&msg)
                .and_then(|()| writer.flush())
                .is_err();
        }
        pending.fetch_sub(msg.len(), Ordering::Release);
    }
}

/// Convert a wait status to a shell-style exit code.
fn wait_code(status: &rustix::process::WaitIdStatus) -> i32 {
    status
        .exit_status()
        .or_else(|| status.terminating_signal().map(|s| 128 + s))
        .unwrap_or(1)
}

/// Child execution mode: literal shell text or managed argv.
pub enum Exec {
    /// Run the spawn's `command`, the text as typed, as `$SHELL -c <command>`.
    Literal,
    /// Run `binary` with `args` directly. Keep the agent as task leader regardless of the
    /// login shell: validate Claude capture and registry records against that PID. With a
    /// resident shell (tcsh, csh, or a wrapper script), the shell would be the leader
    /// instead.
    Managed {
        binary: PathBuf,
        args: Vec<OsString>,
    },
}

impl Task {
    /// Spawn `exec` in a fresh `rows`×`cols` PTY with `scrollback` history
    /// rows. Retain `command` for the UI and recipes: a literal task's typed
    /// text, which is also what its shell runs, or a managed task's program
    /// word. Pass exactly `env` to the child and notify the core through
    /// `waker` on terminal output.
    #[allow(clippy::too_many_arguments)] // All arguments define task launch state.
    pub fn spawn(
        id: u64,
        command: &str,
        exec: Exec,
        cwd: &Path,
        rows: u16,
        cols: u16,
        scrollback: usize,
        env: &[(OsString, OsString)],
        waker: &Waker,
    ) -> io::Result<Self> {
        let process = Process::spawn(command, exec, cwd, rows, cols, scrollback, env, waker)?;
        Ok(Self {
            process: Some(process),
            ..Self::stopped(id, command.to_string(), cwd.to_path_buf(), None, None)
        })
    }

    /// Create a task with no run from a stopped session entry. Press `r` to
    /// start it. Resolve `harness` by name alone; look up the binary at rerun.
    /// Use the stored `resume_id` to resume the conversation at that point.
    pub fn stopped(
        id: u64,
        command: String,
        cwd: PathBuf,
        harness: Option<&'static dyn crate::harness::Harness>,
        resume_id: Option<String>,
    ) -> Self {
        Self {
            id,
            summary_adapter: crate::harness::select(&command),
            command,
            cwd,
            tagged: false,
            group: None,
            name: None,
            harness,
            run: 0,
            resume_id,
            process: None,
        }
    }

    /// Check the capture file, then the live registry, then the spawn-time ID. A
    /// managed CLI can select a session after launch, so validate captured IDs
    /// through the harness with the task leader's PID. If a source has no valid ID,
    /// check the next source. For literal tasks, return `None`; for stopped
    /// tasks, the stored ID.
    pub fn current_resume_id(&self) -> Option<String> {
        if let (Some(h), Some(p)) = (self.harness, &self.process) {
            if let Some(path) = &p.capture_file
                && let Ok(payload) = std::fs::read_to_string(path)
                && let Some(id) = h.parse_capture(&payload, p.pid())
            {
                return Some(id);
            }
            if let Some(pid) = p.pid()
                && let Some(id) =
                    h.live_session_id(pid, &self.cwd, p.spawned_at, p.harness_home.as_deref())
            {
                return Some(id);
            }
        }
        self.resume_id.clone()
    }

    /// Check for a conversation in the current run. In addition to a resume at launch or
    /// an observed turn (see [`Process::has_conversation`]), check the capture file. The
    /// user can open a conversation with `/resume` in Claude, omp, or agy before running
    /// a turn.
    pub fn has_conversation(&self) -> bool {
        let Some(p) = &self.process else {
            return false;
        };
        p.has_conversation()
            || self
                .harness
                .zip(p.capture_file.as_ref())
                .and_then(|(h, path)| Some((h, std::fs::read_to_string(path).ok()?)))
                .is_some_and(|(h, payload)| h.opened_conversation(&payload, p.pid()))
    }

    /// Decide whether to discard `id` on rerun. Return `true` in either case below.
    ///
    /// - We captured `id`, saw no conversation, and confirmed a missing transcript at
    ///   the reported path.
    /// - We read no capture data and identified a refusal to resume `id` from the exit
    ///   code and final screen. Count the refusal only if we can identify the same
    ///   `binary` and have the same `home` for both launches. The user may still be able
    ///   to resume with another `claude` on `PATH` or a different configuration directory.
    ///
    /// For a stopped task, return `false` because we have no run to check.
    pub fn nothing_to_resume(
        &self,
        id: &str,
        home: Option<&Path>,
        binary: Option<&crate::harness::BinaryIdentity>,
    ) -> bool {
        let (Some(h), Some(p)) = (self.harness, &self.process) else {
            return false;
        };
        let payload = p
            .capture_file
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_default();
        if let Some(reported) = h.parse_capture(&payload, p.pid()) {
            return reported == id
                && !self.has_conversation()
                && h.transcript_missing(&payload, p.pid());
        }
        // If the user launched Claude as a child of a wrapper, we reject the hook
        // payload for a PID mismatch. We could still see a quoted error in that
        // session, so check the screen only when we read no payload at all.
        payload.is_empty()
            && p.harness_home.as_deref() == home
            && binary.is_some()
            && p.binary.as_ref() == binary
            && p.exit_code
                .is_some_and(|code| h.refused_resume(id, code, &p.parser.lock().live_rows()))
    }

    /// Resolve the dashboard preview through the provenance cascade under
    /// the grid lock (see [`crate::preview`]). Use the caller's tick instant
    /// `now` for every task in a snapshot. For a stopped task, return an empty,
    /// frozen floor preview: there is no grid to inspect.
    pub fn resolve_preview(&mut self, now: Instant) -> Preview {
        let Some(p) = &mut self.process else {
            return Preview {
                frozen: true,
                ..Preview::floor(String::new())
            };
        };
        let preview = {
            let emu = p.parser.lock();
            p.preview.resolve(now, &*emu, self.summary_adapter).clone()
        };
        p.conversation |= preview.working;
        preview
    }

    /// Freeze the preview once output is complete. Apply any open `?2026` frame
    /// first to include its buffered output in the preview. Skip stopped tasks,
    /// which have no output.
    pub fn finalize_preview(&mut self) {
        let Some(p) = &mut self.process else {
            return;
        };
        if p.preview.finalized() || !p.output_complete() {
            return;
        }
        let mut emu = p.parser.lock();
        let _ = emu.finish_output();
        p.preview.finalize(&*emu, self.summary_adapter);
    }
}

impl Process {
    /// Spawn `exec` in a fresh `rows`×`cols` PTY with `scrollback` history
    /// rows. For a literal `exec`, run `command` under the launch shell. Pass
    /// exactly `env` to the child and notify the core through `waker` on
    /// terminal output.
    #[allow(clippy::too_many_arguments)] // All arguments define launch state.
    pub fn spawn(
        command: &str,
        exec: Exec,
        cwd: &Path,
        rows: u16,
        cols: u16,
        scrollback: usize,
        env: &[(OsString, OsString)],
        waker: &Waker,
    ) -> io::Result<Self> {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(io::Error::other)?;

        let mut cmd = match exec {
            Exec::Literal => {
                // Read SHELL from the launch context, not the daemon's environment: a zsh
                // client may connect to a daemon started from bash and still require zsh
                // word-splitting. Without SHELL, use the portable default.
                let shell = env_get(env, "SHELL").map_or_else(|| "/bin/sh".into(), OsString::from);
                let mut cmd = CommandBuilder::new(shell);
                // Use a non-interactive shell. Interactive startup files,
                // aliases, and shell functions are not loaded.
                cmd.arg("-c");
                cmd.arg(command);
                cmd
            }
            Exec::Managed { binary, args } => {
                let mut cmd = CommandBuilder::new(binary);
                cmd.args(args);
                cmd
            }
        };
        // The builder inherits the daemon's environment. Clear it before applying
        // the client's environment so keys absent from the client cannot leak in
        // from the client that first autostarted the daemon.
        cmd.env_clear();
        for (k, v) in env {
            cmd.env(k, v);
        }
        // Force a TERM the emulator understands, so color/interactivity are on.
        cmd.env("TERM", "xterm-256color");
        // Override the inherited (stale) PWD so the shell's logical cwd matches
        // where we actually put it. Otherwise prompts and `pwd` lie.
        cmd.env("PWD", cwd.as_os_str());
        cmd.cwd(cwd);

        let child = pair.slave.spawn_command(cmd).map_err(io::Error::other)?;
        // Drop our slave handle: once the child's own fds close, the master
        // read hits EOF and the reader thread can exit.
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader().map_err(io::Error::other)?;
        let writer = pair.master.take_writer().map_err(io::Error::other)?;

        let parser = Arc::new(FairMutex::new(Emulator::new(rows, cols, scrollback)));
        let activity = Arc::new(Mutex::new(Activity::new(Instant::now())));

        // The writer channel exists before the reader thread because the
        // reader forwards probe replies (CPR and friends) through it.
        let (input_tx, input_rx) = channel::<Vec<u8>>();
        let pending_write = Arc::new(AtomicUsize::new(0));

        let handle = {
            let parser = Arc::clone(&parser);
            let activity = Arc::clone(&activity);
            let waker = Arc::clone(waker);
            let input_tx = input_tx.clone();
            let pending = Arc::clone(&pending_write);
            thread::spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        // EOF (child's pty fds all closed) or a read error: the
                        // child likely exited: wake the loop so it reaps promptly
                        // rather than waiting out the idle backstop.
                        Ok(0) | Err(_) => {
                            signal(&waker);
                            break;
                        }
                        Ok(n) => {
                            // Record before the parse: the record is then never
                            // behind the screen.
                            if let Ok(mut a) = activity.lock() {
                                a.output(Instant::now());
                            }
                            let replies = parser.lock().process(&buf[..n]);
                            if !replies.is_empty() {
                                // Probe replies answer the child through the
                                // same writer worker as client input, keeping
                                // PTY writes off this thread.
                                forward_probe_replies(&input_tx, &pending, replies);
                            }
                            // Screen advanced: nudge the core to ship it.
                            signal(&waker);
                        }
                    }
                }
            })
        };

        // Drain whole queued messages on a detached worker. The worker is not
        // joined because a PTY write can block until the slave side closes.
        // After a write error it keeps draining pending-byte accounting.
        {
            let pending = Arc::clone(&pending_write);
            thread::spawn(move || drain_writes(input_rx, writer, &pending));
        }

        // Process-group signalling and `waitid` use the leader PID directly.
        let pid = child.process_id();
        drop(child);
        Ok(Self {
            master: pair.master,
            input_tx: Some(input_tx),
            pending_write,
            pid,
            parser,
            activity,
            handle: Some(handle),
            harness_home: None,
            capture_file: None,
            binary: None,
            preview: PreviewState::new(),
            conversation: false,
            spawned_at: SystemTime::now(),
            exit_code: None,
            finished: None,
            term_sent: None,
            kill_sent: false,
            reaped: false,
        })
    }

    /// Return the session-leader PID.
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Return `"blocked"` while the agent waits on the user, `"working"` during a turn,
    /// or `None` otherwise. Use a current OSC 7501 blocked or working report first.
    /// Otherwise, use the preview from the last tick, including any approval menu or
    /// blocked title we inferred from the screen.
    pub fn busy(&self) -> Option<&'static str> {
        let reported = self.parser.lock().program_status().map(|s| s.state);
        let shown = self.preview.rendered();
        match reported {
            Some(State::Blocked(_)) => Some("blocked"),
            Some(State::Working) => Some("working"),
            // An approval menu scraped from the screen, or a blocked title, is a dialog
            // too, for an agent that does not report it over OSC 7501.
            _ if shown.awaits_user => Some("blocked"),
            _ if shown.working => Some("working"),
            _ => None,
        }
    }

    /// Whether we know of a resumable conversation from `conversation` or a latched
    /// OSC 7501 `working` report. Relaunch a fresh agent without a turn on a fresh ID
    /// because Claude exits with status 1 if asked to resume a pinned ID without a
    /// transcript. Check the emulator because we only resolve previews during `tick`
    /// with a client connected, and the agent can run a turn between connections.
    pub fn has_conversation(&self) -> bool {
        self.conversation || self.parser.lock().reported_working()
    }

    /// Whether we have sent SIGTERM to the process group.
    pub fn terminating(&self) -> bool {
        self.term_sent.is_some()
    }

    /// Latch the exit code and finish time if the leader has exited, without
    /// reaping it. `WNOWAIT` leaves the zombie in place, which is what keeps
    /// the pid (and therefore the pgid) reserved so the group stays signalable
    /// for the run's whole life; see the `reaped` field. The zombie is
    /// collected at teardown, after SIGKILL.
    pub fn poll_exit(&mut self) -> io::Result<()> {
        if self.finished.is_some() || self.reaped {
            return Ok(());
        }
        let Some(pid) = self
            .pid
            .and_then(|p| rustix::process::Pid::from_raw(p as i32))
        else {
            return Ok(());
        };
        let flags = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
        if let Some(status) = waitid(WaitId::Pid(pid), flags)? {
            self.exit_code = Some(wait_code(&status));
            self.finished = Some(Instant::now());
        }
        Ok(())
    }

    /// Whether the child exited and the PTY reader stopped, so no more bytes
    /// can reach the grid. A missing reader handle counts as complete; the
    /// reader treats EOF and read errors identically.
    fn output_complete(&self) -> bool {
        self.finished.is_some() && self.reader_done()
    }

    /// Report whether the reader reached EOF without driving the reap loop.
    pub fn reader_done(&self) -> bool {
        self.handle.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Reap the exited session leader without blocking.
    fn collect(&mut self) {
        if self.reaped {
            return;
        }
        let Some(pid) = self
            .pid
            .and_then(|p| rustix::process::Pid::from_raw(p as i32))
        else {
            // No pid was ever known: nothing waitable or signalable exists.
            self.reaped = true;
            return;
        };
        match waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG,
        ) {
            Ok(Some(status)) => {
                self.reaped = true;
                if self.finished.is_none() {
                    self.exit_code = Some(wait_code(&status));
                    self.finished = Some(Instant::now());
                }
            }
            // Treat an already-reaped leader as collected.
            Err(rustix::io::Errno::CHILD) => self.reaped = true,
            // Still running, or a transient failure: retry next reap pass.
            Ok(None) | Err(_) => {}
        }
    }

    /// After SIGKILL, try to collect the leader without blocking.
    pub fn try_collect(&mut self) -> bool {
        if self.kill_sent {
            self.collect();
        }
        self.reaped
    }

    /// Return the lifecycle and ages at `now`: `Ok` or `Failed` after `poll_exit`
    /// latches the leader's exit, `Idle` after `IDLE_AFTER` without output, or
    /// `Active` otherwise. Compute it for each snapshot; do not store it.
    ///
    /// Read the activity record once: output that lands between two reads would
    /// pair one state with another's age. When its lock is poisoned, use a record
    /// that starts at `now`, so a run whose reader died mid-update reads as
    /// just-active, never as stuck-idle.
    pub fn status(&self, now: Instant) -> Status {
        if let Some(finished) = self.finished {
            return Status {
                lifecycle: if self.exit_code == Some(0) {
                    Lifecycle::Ok
                } else {
                    Lifecycle::Failed
                },
                active_ago: None,
                quiet_ago: None,
                finished_ago: Some(now.duration_since(finished)),
            };
        }
        let activity = self
            .activity
            .lock()
            .map_or_else(|_| Activity::new(now), |a| *a);
        Status {
            lifecycle: if activity.idle(now) {
                Lifecycle::Idle
            } else {
                Lifecycle::Active
            },
            active_ago: Some(activity.active_for(now)),
            quiet_ago: Some(activity.quiet_for(now)),
            finished_ago: None,
        }
    }

    /// Flush an expired `?2026` synchronized update so a stalled child's
    /// buffered frame becomes visible (see [`Emulator::flush_expired_sync`]);
    /// probe replies the flushed bytes generated are forwarded like live
    /// ones. Called from the supervisor's tick (the loop's only periodic
    /// path) because vte re-checks its sync timeout only when bytes arrive.
    pub fn flush_expired_sync(&self) {
        let replies = self.parser.lock().flush_expired_sync();
        if !replies.is_empty()
            && let Some(tx) = &self.input_tx
        {
            forward_probe_replies(tx, &self.pending_write, replies);
        }
    }

    /// Drain OSC 52 clipboard stores captured by this run's emulator.
    pub fn drain_clipboard(&self) -> ClipboardStores {
        self.parser.lock().drain_clipboard()
    }

    /// Full screen as ANSI bytes for attached mode, plus cursor state so we can
    /// place the real cursor where the child put it.
    pub fn formatted(&self) -> (Vec<u8>, (u16, u16), bool) {
        self.parser.lock().formatted()
    }

    /// Return one plain-text string per visible grid row for peek and drag
    /// selection, including a blank final row.
    pub fn screen_lines(&self) -> Vec<String> {
        // `contents()` separates grid rows with `\n`; `split` preserves the
        // trailing empty field that represents a blank final row.
        self.parser
            .lock()
            .contents()
            .split('\n')
            .map(str::to_string)
            .collect()
    }

    /// Resize the PTY and the grid at `now`. A full-screen child redraws on
    /// SIGWINCH, so for `REDRAW_WINDOW` output does not wake an idle task.
    /// Compare against the PTY's own size, as the kernel does: when it is
    /// unchanged there is no SIGWINCH and nothing redraws.
    pub fn resize(&self, rows: u16, cols: u16, now: Instant) -> io::Result<()> {
        let size = PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        };
        // Open the window first: the child can answer before `resize` returns.
        if self.master.get_size().ok() != Some(size)
            && let Ok(mut a) = self.activity.lock()
        {
            a.resized(now);
        }
        self.master.resize(size).map_err(io::Error::other)?;
        self.parser.lock().resize(rows, cols);
        Ok(())
    }

    /// Return the viewport to live, then queue `bytes` for the PTY as one
    /// message without blocking the caller. Refuse it whole if admission would
    /// exceed `MAX_PENDING_WRITE`.
    pub fn send_input(&self, bytes: Vec<u8>) -> Result<(), WriteRefused> {
        self.scroll_view(ScrollAction::Live);
        self.queue_write(bytes)
    }

    /// Admit one whole message to the writer queue, or refuse it whole.
    fn queue_write(&self, msg: Vec<u8>) -> Result<(), WriteRefused> {
        // A force-killed run has no writer queue; discard subsequent input.
        let Some(tx) = &self.input_tx else {
            return Ok(());
        };
        admit_write(tx, &self.pending_write, msg)
    }

    /// Move the scrollback viewport, clamped to retained history.
    pub fn scroll_view(&self, action: ScrollAction) {
        self.parser.lock().scroll(action);
    }

    /// Rows the viewport is scrolled back from live output.
    pub fn scroll_offset(&self) -> usize {
        self.parser.lock().scrollback()
    }

    /// Encode a paste using the child's bracketed-paste mode, read under the
    /// grid lock, then queue it as one PTY write.
    pub fn send_paste(&self, content: &[u8]) -> Result<(), WriteRefused> {
        let bracketed = self.parser.lock().bracketed_paste();
        self.send_input(input::paste_bytes(bracketed, content))
    }

    /// Encode and queue one mouse action using the child's screen modes.
    /// Unsupported actions send nothing.
    pub fn send_mouse(&self, kind: MouseKind, col: u16, row: u16) -> Result<(), WriteRefused> {
        let bytes = {
            let p = self.parser.lock();
            input::mouse_bytes(&p, kind, col, row)
        };
        bytes.map_or(Ok(()), |b| self.send_input(b))
    }

    /// Encode and queue one key using the child's cursor-key mode, read under
    /// the grid lock. Unsupported combinations send nothing.
    pub fn send_key(&self, code: Key, mods: Mods) -> Result<(), WriteRefused> {
        let bytes = {
            let p = self.parser.lock();
            input::key_bytes(p.application_cursor(), code, mods)
        };
        bytes.map_or(Ok(()), |b| self.send_input(b))
    }

    /// Return the child's mouse, alternate-screen, and alternate-scroll modes
    /// for `ScreenView`.
    pub fn input_hints(&self) -> (bool, bool, bool) {
        let p = self.parser.lock();
        (
            p.mouse_protocol_mode() != crate::emulator::MouseProtocolMode::None,
            p.alternate_screen(),
            p.alternate_scroll(),
        )
    }

    /// Ask the whole run to exit: SIGTERM to the process *group*, not just the
    /// direct child, so every group member gets it, including background
    /// children a `cmd &` left behind (a non-interactive shell's `&` creates no
    /// new group, so they never leave this one). TERM, not KILL: the child gets a
    /// chance to flush and clean up. The supervisor owns the escalation:
    /// `overdue` turns true once the grace elapses, and `force_kill` finishes it.
    ///
    /// Safe even after the leader exits: the unreaped zombie reserves the pgid
    /// (see `reaped`), and a TERM into a group with no live members is a no-op.
    /// Idempotent: the first TERM starts the grace clock; repeats don't reset it.
    pub fn terminate(&mut self) {
        if !self.reaped && self.term_sent.is_none() {
            if let Some(pid) = self.pid {
                let _ = killpg(Pid::from_raw(pid as i32), Signal::SIGTERM);
            }
            self.term_sent = Some(Instant::now());
        }
    }

    /// Whether a TERM request has exceeded its grace period without SIGKILL.
    pub fn overdue(&self, now: Instant, grace: Duration) -> bool {
        !self.kill_sent
            && self
                .term_sent
                .is_some_and(|t| now.duration_since(t) >= grace)
    }

    /// Send SIGKILL to the process group without waiting for it to exit.
    pub fn force_kill(&mut self) {
        if !self.reaped
            && let Some(pid) = self.pid
        {
            let _ = killpg(Pid::from_raw(pid as i32), Signal::SIGKILL);
        }
        self.kill_sent = true;
        self.handle.take(); // drop the JoinHandle -> detach, never block
        // Stop admitting input without joining a worker that may still be in
        // a PTY write. Killing the process group closes the slave side, which
        // unblocks the worker and EOFs the reader; the reader's own sender
        // clone drops when it exits, closing the queue.
        self.input_tx.take();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // The last-resort backstop, not the policy point: guarantees no
        // orphaned process tree regardless of how a run leaves scope. Graceful
        // TERM-first teardown happens above this, in the supervisor. The
        // collect is best-effort: an already-exited leader reaps instantly; one
        // still dying from the KILL reparents to init, which collects it.
        self.force_kill();
        self.collect();
    }
}

#[cfg(test)]
#[path = "task_tests.rs"]
mod tests;
