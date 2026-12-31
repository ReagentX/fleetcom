//! Resize a private PTY while waiting for the daemon and while typing.
//! If we miss a resize, we keep drawing at the old size until the next one.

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

/// Stop waiting on success. Allow up to ten seconds before failing.
const LIMIT: Duration = Duration::from_secs(10);

/// Bytes of client output to include in a failure message.
const TAIL: usize = 600;

const COLS: u16 = 80;
const START_ROWS: u16 = 24;
const NEW_ROWS: u16 = 25;

/// Write more than a PTY buffer of keystrokes to confirm ongoing reads.
const FLOWING: usize = 32 * 1024;

/// With crossterm's default Unix event source, we only lose the resize
/// when we see input first. If we stop the client between the readiness
/// notification and the read, we may see the resize first instead (about
/// one round in five on macOS). Repeat with fresh clients.
const ROUNDS: usize = 5;

/// A client process, its private PTY, and the output collected so far.
struct Client {
    child: Box<dyn Child + Send + Sync>,
    master: Box<dyn MasterPty + Send>,
    /// Transfer ownership to the writer thread in `hold_key`.
    writer: Option<Box<dyn Write + Send>>,
    output: Receiver<Vec<u8>>,
    painted: Vec<u8>,
    // Keep the directory until we reap the client in `Drop`.
    _dir: RuntimeDir,
}

impl Client {
    /// Start the client with `args` in a private scratch directory. Use that
    /// directory for the daemon too unless the caller supplies `runtime`.
    fn start(tag: &str, args: &[&str], runtime: Option<&Path>) -> Self {
        let dir = scratch(tag);
        let pair = native_pty_system().openpty(size(START_ROWS)).unwrap();
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_fleetcom"));
        cmd.args(args);
        // We may be running inside a fleetcom task. Clear the environment
        // so we can't connect to the user's daemon.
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
        // Close our copy so we stop reading on client exit.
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

    /// Write `j` repeatedly in a background thread. With no tasks, we can't
    /// change the selection. After at least `FLOWING` bytes, return a flag
    /// the caller can clear to stop typing.
    fn hold_key(&mut self) -> Arc<AtomicBool> {
        let mut writer = self.writer.take().unwrap();
        let held = Arc::new(AtomicBool::new(true));
        let typed = Arc::new(AtomicUsize::new(0));
        let (hold, count) = (Arc::clone(&held), Arc::clone(&typed));
        // Write on a separate thread so we can resize even with a full PTY buffer.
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

    /// Check for unread input on the slave side of the PTY.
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

    /// Return the byte offset just past `needle` in the client output.
    /// Fail with `why` on timeout or disconnection.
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

    /// Answer the keyboard probe to avoid a two-second timeout. Return all
    /// output through the end of the first frame.
    fn first_frame(&mut self) -> &[u8] {
        self.expect("\x1b[c", "no keyboard probe");
        let writer = self.writer.as_mut().unwrap();
        writer.write_all(b"\x1b[?1;2c").unwrap();
        // Look for the end of the first synchronized update.
        let end = self.expect("\x1b[?2026l", "no first frame");
        &self.painted[..end]
    }

    /// Send `SIGSTOP` and confirm the stop with `waitid`.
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

    /// Include the last `TAIL` bytes of output in the failure message.
    fn tail(&mut self) -> String {
        self.painted.extend(self.output.try_iter().flatten());
        let from = self.painted.len().saturating_sub(TAIL);
        // Use `Debug` to escape control characters.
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

/// Return the escape sequence for column one of row `rows`. Since we draw
/// every row, we can check for this sequence to verify the minimum height.
fn row(rows: u16) -> String {
    format!("\x1b[{rows};1H")
}

/// The offset just past the first `needle` in `text`.
fn end_of(text: &[u8], needle: &str) -> Option<usize> {
    text.windows(needle.len())
        .position(|w| w == needle.as_bytes())
        .map(|at| at + needle.len())
}

/// Resize while waiting for the daemon, before we register a `SIGWINCH`
/// handler. Check the height of the first frame.
#[test]
fn a_resize_while_waiting_for_the_daemon_is_in_the_first_frame() {
    // Declare the daemon first so we drop it last. Otherwise, we risk
    // starting a replacement daemon during cleanup.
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

/// Stop the client during a stream of keystrokes. Confirm unread input
/// before resizing so we have both events pending on resume. Check for
/// a redraw at the new height.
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
        // Stop typing so we can drain the input queue and process the resize.
        held.store(false, Ordering::Relaxed);
        client.expect(
            &row(NEW_ROWS),
            &format!("round {round}: the resize was lost"),
        );
    }
}
