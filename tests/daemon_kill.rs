//! Test daemon shutdown while a client remains attached. Whether the test sends
//! SIGTERM directly or runs `fleetcom --kill`, the daemon must kill each task's
//! process group, remove its socket, and exit.
//!
//! Test also that an empty `FLEETCOM_RUNTIME_DIR` never selects a daemon to start
//! or kill.

mod common;

use std::{
    io::Read,
    path::Path,
    process::{Command, ExitStatus, Stdio},
    time::Duration,
};

use nix::sys::signal::kill;

use common::{KillOnDrop, scratch, spawn_task, start_daemon, stop_daemon, wait_until};

#[test]
fn kill_works_while_a_client_is_attached() {
    let (dir, mut daemon, mut stream) = start_daemon("kill", |_| {});
    let sock = dir.join("default.sock");

    // A long-lived task that records its pid (== its pgid, via setsid).
    let pidfile = dir.join("task.pid");
    let task = spawn_task(
        &mut stream,
        &dir,
        &pidfile,
        &format!("echo $$ > {} && sleep 300", pidfile.display()),
    );

    // Keep `stream` open while `fleetcom --kill` runs.
    let mut killer = Command::new(env!("CARGO_BIN_EXE_fleetcom"))
        .arg("--kill")
        .env("FLEETCOM_RUNTIME_DIR", &*dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let kill_status = wait_until(Duration::from_secs(15), || {
        killer.try_wait().is_ok_and(|s| s.is_some())
    });
    if !kill_status {
        let _ = killer.kill();
        panic!("--kill hung with a client attached");
    }
    assert!(
        killer.wait().unwrap().success(),
        "--kill exited with an error"
    );

    // --kill returning means the teardown is complete: daemon exited, task
    // group-killed, socket removed.
    assert!(
        wait_until(Duration::from_secs(5), || {
            daemon.0.try_wait().is_ok_and(|s| s.is_some())
        }),
        "daemon still running after --kill returned"
    );
    assert!(
        wait_until(Duration::from_secs(5), || kill(task, None).is_err()),
        "task survived --kill"
    );
    assert!(!sock.exists(), "socket file left behind");
}

#[test]
fn sigterm_kills_daemon_and_its_tasks() {
    let (dir, mut daemon, mut stream) = start_daemon("sigterm", |_| {});
    let sock = dir.join("default.sock");

    // Record the setsid shell's PID; it is also the task's process-group ID.
    let pidfile = dir.join("task.pid");
    let task = spawn_task(
        &mut stream,
        &dir,
        &pidfile,
        &format!("echo $$ > {} && sleep 300", pidfile.display()),
    );
    // Use signal 0 only to check that the task exists.
    assert!(
        kill(task, None).is_ok(),
        "task should be alive before SIGTERM"
    );

    // Send SIGTERM while this client remains attached. Verify the signal flag
    // interrupts `run_loop` during the client loop, not only the idle accept loop.
    stop_daemon(&mut daemon);

    // Daemon shutdown kills the task process group. Wait for init to reap the
    // reparented child before signal 0 reports `ESRCH`.
    let task_dead = wait_until(Duration::from_secs(5), || kill(task, None).is_err());
    assert!(task_dead, "task survived the daemon's SIGTERM shutdown");

    // Assert that clean shutdown removed the socket.
    assert!(!sock.exists(), "socket file left behind");
}

/// Run the binary with an empty `FLEETCOM_RUNTIME_DIR` and return its exit status
/// and stderr. No terminal is attached.
///
/// Clear the environment and point every fallback at `root`: if the refusal is
/// broken, the run must land there, never on the user's live daemon. A daemon
/// started by such a run never exits, so bound the wait and kill it.
fn run_with_empty_runtime_dir(root: &Path, args: &[&str]) -> (ExitStatus, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fleetcom"));
    cmd.args(args)
        .env_clear()
        .env("FLEETCOM_RUNTIME_DIR", "")
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for fallback in ["XDG_RUNTIME_DIR", "TMPDIR", "HOME", "FLEETCOM_CONFIG_DIR"] {
        cmd.env(fallback, root);
    }
    let mut child = KillOnDrop(cmd.spawn().unwrap());
    assert!(
        wait_until(Duration::from_secs(10), || {
            child.0.try_wait().is_ok_and(|s| s.is_some())
        }),
        "{args:?} kept running"
    );
    let mut stderr = String::new();
    let mut pipe = child.0.stderr.take().unwrap();
    pipe.read_to_string(&mut stderr).unwrap();
    (child.0.wait().unwrap(), stderr)
}

/// Refuse in every mode that would use a daemon or run a task, and create nothing.
/// The client modes are refused before the check for a terminal, so they need none
/// here.
#[test]
fn an_empty_runtime_dir_is_refused_before_anything_is_created() {
    for args in [&["--kill"][..], &["--daemon"], &["--foreground"], &[]] {
        let root = scratch("empty_runtime");
        let (status, stderr) = run_with_empty_runtime_dir(&root, args);
        assert_eq!(
            stderr, "fleetcom: FLEETCOM_RUNTIME_DIR is empty; unset it or set it to a directory\n",
            "{args:?}"
        );
        assert_eq!(status.code(), Some(1), "{args:?}");
        let created: Vec<_> = std::fs::read_dir(&*root).unwrap().collect();
        assert!(created.is_empty(), "{args:?} created {created:?}");
    }
}

/// Modes that use no runtime directory ignore the variable.
#[test]
fn an_empty_runtime_dir_does_not_affect_the_other_modes() {
    let root = scratch("empty_runtime_other");
    for args in [&["--help"][..], &["--version"]] {
        let (status, stderr) = run_with_empty_runtime_dir(&root, args);
        assert!(status.success(), "{args:?}: {stderr}");
    }
    // The capture modes refuse these inputs with status 1 and no output.
    for args in [&["--codex-notify-v1", "{}"], &["--agy-state-v1", "1"]] {
        let (_, stderr) = run_with_empty_runtime_dir(&root, args);
        assert_eq!(stderr, "", "{args:?}");
    }
}
