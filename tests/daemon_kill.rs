//! With a client attached, send SIGTERM directly or run `fleetcom --kill`.
//! In both cases, check for termination of each task's process group,
//! removal of the socket, and daemon exit.
//!
//! With an empty `FLEETCOM_RUNTIME_DIR`, verify that we refuse to start
//! or kill a daemon.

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

/// Run without a terminal and with an empty `FLEETCOM_RUNTIME_DIR`.
/// Return the exit status and stderr.
///
/// Clear the environment and point every fallback at `root` so we can't
/// reach the user's daemon even if we accept the empty value. Kill the
/// child on timeout in case we started a persistent daemon.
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

/// Reject an empty override before creating any files or checking for
/// a terminal, including with `--foreground`.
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

/// Ignore the override in modes without a runtime directory.
#[test]
fn an_empty_runtime_dir_does_not_affect_the_other_modes() {
    let root = scratch("empty_runtime_other");
    for args in [&["--help"][..], &["--version"]] {
        let (status, stderr) = run_with_empty_runtime_dir(&root, args);
        assert!(status.success(), "{args:?}: {stderr}");
    }
    // Expect a silent rejection (status 1) for these invalid capture inputs.
    for args in [&["--codex-notify-v1", "{}"], &["--agy-state-v1", "1"]] {
        let (_, stderr) = run_with_empty_runtime_dir(&root, args);
        assert_eq!(stderr, "", "{args:?}");
    }
}
