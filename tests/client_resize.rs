//! Run the real client on a private PTY and resize it at the moments a resize is easily
//! lost: while it waits for the daemon, and while input is pending. A client that loses
//! the resize keeps the old size until the next one.

mod common;

use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{Receiver, channel},
    },
    thread,
    time::{Duration, Instant},
};

use nix::{
    libc::O_NOCTTY,
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use rustix::process::{WaitId, WaitIdOptions, waitid};

use common::{RuntimeDir, scratch, start_daemon, wait_until};

/// Reached only on failure: a passing wait ends as soon as its condition holds.
const LIMIT: Duration = Duration::from_secs(10);

/// How much of the client's output a failure quotes, in bytes.
const TAIL: usize = 600;

const COLS: u16 = 80;
const START_ROWS: u16 = 24;
const NEW_ROWS: u16 = 25;

/// Keys to type before a client counts as busy reading: far more than a PTY holds unread.
const FLOWING: usize = 32 * 1024;

/// Clients to type at and resize. crossterm's default event source loses a resize only if
/// the client learns of the typing first. A client stopped between learning of it and
/// reading it can learn of the resize first instead: about one round in five on macOS.
const ROUNDS: usize = 5;

/// The real client on its own PTY, and everything it has written there.
struct Client {
    child: Box<dyn Child + Send + Sync>,
    master: Box<dyn MasterPty + Send>,
    /// Taken by `hold_key`.
    writer: Option<Box<dyn Write + Send>>,
    output: Receiver<Vec<u8>>,
    painted: Vec<u8>,
    // Removed after `Drop` has reaped the client.
    _dir: RuntimeDir,
}

impl Client {
    /// Start the client with `args`. `runtime` is the directory of the daemon to use. Without
    /// one, every directory is the client's own scratch directory.
    fn start(tag: &str, args: &[&str], runtime: Option<&Path>) -> Self {
        let dir = scratch(tag);
        let pair = native_pty_system().openpty(size(START_ROWS)).unwrap();
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_fleetcom"));
        cmd.args(args);
        // Inherit nothing: the test itself may run inside a fleetcom task, and the client
        // must never find the user's daemon.
        cmd.env_clear();
        cmd.env("PATH", "/usr/bin:/bin");
        cmd.env("SHELL", "/bin/sh");
        cmd.env("TERM", "xterm-256color");
        for key in ["HOME", "TMPDIR", "XDG_RUNTIME_DIR", "FLEETCOM_CONFIG_DIR"] {
            cmd.env(key, &*dir);
        }
        cmd.env("FLEETCOM_RUNTIME_DIR", runtime.unwrap_or(&dir));
        cmd.cwd(&*dir);
        let child = pair.slave.spawn_command(cmd).unwrap();
        // Hold no slave descriptor: the reader ends when the client's copies close.
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader().unwrap();
        let (tx, output) = channel();
        thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                if tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });

        Self {
            child,
            writer: Some(pair.master.take_writer().unwrap()),
            master: pair.master,
            output,
            painted: Vec::new(),
            _dir: dir,
        }
    }

    fn pid(&self) -> Pid {
        Pid::from_raw(self.child.process_id().unwrap() as i32)
    }

    /// Type `j` without pause until the returned flag is cleared. It moves the selection
    /// down: nothing in an empty fleet. Return once the client is busy reading.
    fn hold_key(&mut self) -> Arc<AtomicBool> {
        let mut writer = self.writer.take().unwrap();
        let held = Arc::new(AtomicBool::new(true));
        let typed = Arc::new(AtomicUsize::new(0));
        let (hold, count) = (Arc::clone(&held), Arc::clone(&typed));
        // The PTY blocks the writer whenever the client is behind.
        thread::spawn(move || {
            let keys = [b'j'; 512];
            while hold.load(Ordering::Relaxed) && writer.write_all(&keys).is_ok() {
                count.fetch_add(keys.len(), Ordering::Relaxed);
            }
        });
        let flowing = wait_until(LIMIT, || typed.load(Ordering::Relaxed) >= FLOWING);
        assert!(flowing, "the client stopped reading; {}", self.tail());
        held
    }

    /// Whether the PTY holds input that the client has not read.
    fn has_unread_input(&self) -> bool {
        let tty = File::options()
            .read(true)
            .custom_flags(O_NOCTTY)
            .open(self.master.tty_name().unwrap())
            .unwrap();
        rustix::io::ioctl_fionread(tty).unwrap() > 0
    }

    fn resize(&self, rows: u16) {
        self.master.resize(size(rows)).unwrap();
    }

    /// Wait until the client has written `needle`, and return the offset of its end. Fail
    /// with `why` after `LIMIT`, or as soon as the client is gone.
    fn expect(&mut self, needle: &str, why: &str) -> usize {
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(end) = end_of(&self.painted, needle) {
                return end;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            match self.output.recv_timeout(left) {
                Ok(bytes) => self.painted.extend(bytes),
                Err(e) => panic!("{why}: {e}; {}", self.tail()),
            }
        }
    }

    /// Answer the startup keyboard probe, then wait for the first frame and return it with
    /// everything before it. The client waits 2 s for a terminal that does not answer.
    fn first_frame(&mut self) -> &[u8] {
        self.expect("\x1b[c", "no keyboard probe");
        let writer = self.writer.as_mut().unwrap();
        writer.write_all(b"\x1b[?1;2c").unwrap();
        // Every frame is one synchronized update.
        let end = self.expect("\x1b[?2026l", "no first frame");
        &self.painted[..end]
    }

    /// Stop the client and wait until the kernel reports it stopped.
    fn stop(&mut self) {
        kill(self.pid(), Signal::SIGSTOP).unwrap();
        let pid = rustix::process::Pid::from_raw(self.pid().as_raw()).unwrap();
        let stopped = wait_until(LIMIT, || {
            waitid(
                WaitId::Pid(pid),
                WaitIdOptions::STOPPED | WaitIdOptions::NOHANG,
            )
            .is_ok_and(|status| status.is_some_and(|s| s.stopped()))
        });
        assert!(stopped, "the client did not stop; {}", self.tail());
    }

    /// The end of what the client has written, for a failure message.
    fn tail(&mut self) -> String {
        self.painted.extend(self.output.try_iter().flatten());
        let from = self.painted.len().saturating_sub(TAIL);
        // `Debug` escapes the control characters.
        let text = String::from_utf8_lossy(&self.painted[from..]);
        format!("its output ends with {text:?}")
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn size(rows: u16) -> PtySize {
    PtySize {
        rows,
        cols: COLS,
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// The cursor move that begins screen row `rows`. Every frame draws all its rows, so this
/// is written only for a terminal at least that tall.
fn row(rows: u16) -> String {
    format!("\x1b[{rows};1H")
}

/// The offset just past the first `needle` in `text`.
fn end_of(text: &[u8], needle: &str) -> Option<usize> {
    text.windows(needle.len())
        .position(|w| w == needle.as_bytes())
        .map(|at| at + needle.len())
}

/// Draw the first frame for a resize made while the client waits for the daemon. That wait
/// has no time limit, and the client has no `SIGWINCH` handler until its keyboard probe.
#[test]
fn a_resize_while_waiting_for_the_daemon_is_in_the_first_frame() {
    // Bound before the client, so dropped after it: a client that finds no daemon starts
    // one.
    let (dir, _daemon, slot) = start_daemon("resize_wait", |_| {});
    let mut client = Client::start("resize_wait_client", &[], Some(&dir));
    client.expect("serving another client", "no notice of the wait");
    client.resize(NEW_ROWS);
    // Free the daemon's one client slot.
    drop(slot);
    let drawn = end_of(client.first_frame(), &row(NEW_ROWS)).is_some();
    assert!(
        drawn,
        "the first frame is not for {NEW_ROWS} rows; {}",
        client.tail()
    );
}

/// Draw the new size when a resize comes while typing is unread. The client is stopped as it
/// reads, so the resize is certain to come after keys that are still in the PTY, and both are
/// pending when the client continues.
#[test]
fn a_resize_that_arrives_with_typing_is_painted() {
    for round in 1..=ROUNDS {
        let mut client = Client::start("resize_typing", &["--foreground"], None);
        client.first_frame();
        let held = client.hold_key();
        client.stop();
        let unread = wait_until(LIMIT, || client.has_unread_input());
        assert!(unread, "no typing is pending; {}", client.tail());
        client.resize(NEW_ROWS);
        kill(client.pid(), Signal::SIGCONT).unwrap();
        // The client reads typing before it looks for a resize.
        held.store(false, Ordering::Relaxed);
        client.expect(
            &row(NEW_ROWS),
            &format!("round {round}: the resize was lost"),
        );
    }
}
