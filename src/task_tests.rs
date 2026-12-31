use std::sync::atomic::AtomicBool;

use super::*;
use crate::{
    preview::ScreenFacts,
    protocol::PreviewSource,
    testutil::{
        env_here, here, install_resident_shell, read_pid, sh_env, temp, wait_until, with_shell,
        write_executable,
    },
};

/// Run reader tests without a core-loop waker.
fn no_waker() -> Waker {
    Arc::new(Mutex::new(None))
}

/// Spawn a task with a 24x80 grid, 2000 rows of scrollback, and this process's
/// working directory.
fn spawn_with(id: u64, command: &str, exec: Exec, env: &[(OsString, OsString)]) -> Task {
    Task::spawn(id, command, exec, &here(), 24, 80, 2000, env, &no_waker()).unwrap()
}

/// Spawn a literal task with this process's environment.
fn spawn(id: u64, command: &str) -> Task {
    spawn_with(id, command, Exec::Literal, &env_here())
}

/// Spawn a literal task with `SHELL=/bin/sh` so background jobs and `trap`s
/// use consistent shell behavior in process-group tests.
fn spawn_sh(id: u64, command: &str) -> Task {
    spawn_with(id, command, Exec::Literal, &sh_env())
}

/// Poll until the child has exited; the reader may still be running.
fn wait_finished(t: &mut Task) {
    assert!(
        wait_until(Duration::from_secs(5), || {
            t.process.as_mut().unwrap().poll_exit().unwrap();
            t.process.as_ref().unwrap().finished.is_some()
        }),
        "task never finished"
    );
}

/// Wait for child exit and reader EOF before checking the complete grid output.
fn wait_complete(t: &mut Task) {
    assert!(
        wait_until(Duration::from_secs(60), || {
            t.process.as_mut().unwrap().poll_exit().unwrap();
            t.process.as_ref().unwrap().output_complete()
        }),
        "child never completed"
    );
}

/// End-to-end plumbing: spawn under a PTY, the reader thread feeds the
/// emulator, the screen reflects the output, and the exit code is latched.
#[test]
fn spawn_reads_output_and_exits_zero() {
    let mut t = spawn(1, "printf 'alpha\\nomega\\n'");
    let mut preview = String::new();
    wait_until(Duration::from_secs(5), || {
        t.process.as_mut().unwrap().poll_exit().unwrap();
        preview = t.resolve_preview(Instant::now()).text;
        t.process.as_ref().unwrap().finished.is_some() && preview.contains("omega")
    });
    assert_eq!(t.process.as_ref().unwrap().exit_code, Some(0));
    assert!(preview.contains("omega"), "preview was {preview:?}");
    t.process.as_mut().unwrap().terminate();
}

#[test]
fn nonzero_exit_is_recorded() {
    let mut t = spawn(2, "exit 3");
    wait_finished(&mut t);
    assert_eq!(t.process.as_ref().unwrap().exit_code, Some(3));
    assert_eq!(
        lifecycle(t.process.as_ref().unwrap(), Instant::now()),
        Lifecycle::Failed
    );
    t.process.as_mut().unwrap().terminate();
}

/// The state and age drawn for a live run with record `a`, as `(idle, age)`.
fn shown(a: &Activity, now: Instant) -> (bool, Duration) {
    if a.idle(now) {
        (true, a.quiet_for(now))
    } else {
        (false, a.active_for(now))
    }
}

/// The lifecycle of `p` at `now`.
fn lifecycle(p: &Process, now: Instant) -> Lifecycle {
    p.status(now).lifecycle
}

/// Everything `a` says about activity, without the redraw window.
fn recorded(a: &Activity) -> (Instant, Instant) {
    (a.stretch_start, a.last_output)
}

/// The smallest step past a boundary.
const TICK: Duration = Duration::from_nanos(1);

/// Steady output is one stretch: from launch for a build, and from the first
/// output of the turn for an agent opened three days before.
#[test]
fn active_age_is_measured_from_the_start_of_the_stretch() {
    let launch = Instant::now();
    let mut build = Activity::new(launch);
    let mut now = launch;
    for _ in 0..240 {
        now += Duration::from_secs(1);
        build.output(now);
    }
    assert_eq!(shown(&build, now), (false, Duration::from_mins(4)));

    let mut agent = Activity::new(launch);
    let turn = launch + Duration::from_hours(72);
    assert_eq!(shown(&agent, turn), (true, Duration::from_hours(72)));
    now = turn;
    agent.output(now);
    while now < turn + Duration::from_mins(5) {
        now += Duration::from_millis(400);
        agent.output(now);
    }
    assert_eq!(shown(&agent, now), (false, Duration::from_mins(5)));
}

/// A print every 60 s counts from 0 s to 59 s and starts again. The hand-over from
/// Active to Idle is continuous: both ages are measured from the same print.
#[test]
fn a_periodic_print_counts_up_and_starts_again() {
    let launch = Instant::now();
    let mut a = Activity::new(launch);
    for minute in 0..4 {
        let print = launch + Duration::from_mins(minute);
        a.output(print);
        for s in 0..60 {
            let age = Duration::from_secs(s);
            assert_eq!(shown(&a, print + age), (s > 10, age), "minute {minute}");
        }
        assert_eq!(shown(&a, print + IDLE_AFTER), (false, IDLE_AFTER));
        assert_eq!(
            shown(&a, print + IDLE_AFTER + TICK),
            (true, IDLE_AFTER + TICK)
        );
    }
}

/// Only a gap of more than `IDLE_AFTER` ends a stretch.
#[test]
fn a_stretch_ends_only_after_the_idle_threshold() {
    let launch = Instant::now();
    let mut a = Activity::new(launch);
    let at_threshold = launch + IDLE_AFTER;
    a.output(at_threshold);
    assert_eq!(recorded(&a), (launch, at_threshold));

    let past = at_threshold + IDLE_AFTER + TICK;
    a.output(past);
    assert_eq!(recorded(&a), (past, past));
}

/// Redraws leave an idle task idle, with its age running on from the last real
/// output. The window includes its last instant; the first output after it is work
/// and starts a stretch, whether or not that work began inside the window.
#[test]
fn a_redraw_changes_neither_the_state_nor_the_age_of_an_idle_task() {
    let launch = Instant::now();
    let mut a = Activity::new(launch);
    let resize = launch + Duration::from_mins(12);
    assert_eq!(shown(&a, resize), (true, Duration::from_mins(12)));
    a.resized(resize);
    for after in [
        Duration::ZERO,
        Duration::from_millis(390),
        REDRAW_WINDOW - TICK,
        REDRAW_WINDOW,
    ] {
        a.output(resize + after);
        assert_eq!(recorded(&a), (launch, launch), "output {after:?} after");
        assert_eq!(
            shown(&a, resize + after),
            (true, Duration::from_mins(12) + after)
        );
    }

    let work = resize + REDRAW_WINDOW + TICK;
    a.output(work);
    assert_eq!(recorded(&a), (work, work));
    assert_eq!(shown(&a, work), (false, Duration::ZERO));
}

/// Drag a window edge for 15 s, resizing every 500 ms, while a task prints every
/// 200 ms. It stays Active throughout and its stretch keeps its start.
#[test]
fn a_drag_does_not_interrupt_a_working_task() {
    let launch = Instant::now();
    let mut a = Activity::new(launch);
    let drag = 60_000..75_000;
    for ms in (0..90_000).step_by(100) {
        let now = launch + Duration::from_millis(ms);
        if drag.contains(&ms) && ms % 500 == 0 {
            a.resized(now);
        }
        if ms % 200 == 0 {
            a.output(now);
        }
        assert_eq!(shown(&a, now), (false, now - launch));
    }
}

/// Gaps shorter than the threshold never read as idle, with a resize 0.5 s before
/// one of the prints: that print counts, so it does not join two gaps into one.
#[test]
fn sub_window_quiet_gaps_never_read_as_idle() {
    for gap in [6_000, 9_000] {
        let launch = Instant::now();
        let mut a = Activity::new(launch);
        for ms in (0..=gap * 5).step_by(500) {
            let now = launch + Duration::from_millis(ms);
            if ms == gap * 3 - 500 {
                a.resized(now);
            }
            if ms % gap == 0 {
                a.output(now);
            }
            assert_eq!(shown(&a, now), (false, now - launch), "gap {gap} ms");
        }
    }
}

/// Drag a window edge for 15 s over an idle task that redraws at every step. It
/// stays Idle and its age runs on from the last real output.
#[test]
fn a_drag_does_not_wake_an_idle_task() {
    let launch = Instant::now();
    let mut a = Activity::new(launch);
    let drag = launch + Duration::from_mins(12);
    for step in 0..30 {
        let resize = drag + Duration::from_millis(500) * step;
        a.resized(resize);
        let redraw = resize + Duration::from_millis(100);
        a.output(redraw);
        assert_eq!(recorded(&a), (launch, launch));
        assert_eq!(shown(&a, redraw), (true, redraw - launch));
    }
}

/// Whether output counts is decided when it arrives, not when the window opens.
/// Cross the idle threshold inside the window: output counts up to the threshold,
/// and after it only once the window has closed.
#[test]
fn an_open_window_ignores_output_only_past_the_idle_threshold() {
    let launch = Instant::now();
    let mut a = Activity::new(launch);
    let resize = launch + Duration::from_millis(9_500);
    a.resized(resize);

    for before in [resize, launch + IDLE_AFTER] {
        let mut a = a;
        a.output(before);
        assert_eq!(recorded(&a), (launch, before));
    }

    for after in [launch + IDLE_AFTER + TICK, resize + REDRAW_WINDOW] {
        a.output(after);
        assert_eq!(recorded(&a), (launch, launch));
    }
    let work = resize + REDRAW_WINDOW + TICK;
    a.output(work);
    assert_eq!(recorded(&a), (work, work));
}

/// Accepted: a task that went quiet less than `IDLE_AFTER` before a resize counts its
/// redraw as output. It stays Active longer, and its idle age is measured from the
/// redraw. During a drag each redraw counts in turn, because the task never turns idle.
#[test]
fn a_redraw_counts_while_the_task_is_not_yet_idle() {
    let launch = Instant::now();
    let last = launch + Duration::from_mins(4);
    let resize = last + Duration::from_secs(9);
    let mut a = Activity {
        last_output: last,
        ..Activity::new(launch)
    };
    let mut dragged = a;

    a.resized(resize);
    let redraw = resize + Duration::from_millis(390);
    a.output(redraw);
    assert_eq!(recorded(&a), (launch, redraw));
    let threshold = redraw + IDLE_AFTER;
    assert_eq!(shown(&a, threshold), (false, threshold - launch));
    assert_eq!(shown(&a, threshold + TICK), (true, IDLE_AFTER + TICK));

    let mut now = resize;
    for _ in 0..30 {
        now += Duration::from_millis(500);
        dragged.resized(now);
        dragged.output(now);
    }
    assert_eq!(recorded(&dragged), (launch, now));
}

/// The window is measured from the latest resize.
#[test]
fn a_second_resize_extends_the_window() {
    let launch = Instant::now();
    let first = launch + Duration::from_mins(12);
    let second = first + Duration::from_millis(800);
    let mut a = Activity::new(launch);
    a.resized(first);
    a.resized(second);
    for redraw in [first + REDRAW_WINDOW + TICK, second + REDRAW_WINDOW] {
        a.output(redraw);
        assert_eq!(recorded(&a), (launch, launch));
    }
    let work = second + REDRAW_WINDOW + TICK;
    a.output(work);
    assert_eq!(recorded(&a), (work, work));
}

/// A live task becomes idle only after the quiet threshold; output resets it.
#[test]
fn lifecycle_crosses_idle_threshold_and_resets_on_activity() {
    let mut t = spawn(5, "sleep 5");
    let p = t.process.as_mut().unwrap();
    // `sleep` writes nothing, so the record keeps its launch value and the
    // injected `now`s measure against a fixed instant.
    let launch = p.activity.lock().unwrap().last_output;
    assert_eq!(lifecycle(p, launch + IDLE_AFTER), Lifecycle::Active);

    let past = launch + IDLE_AFTER + TICK;
    assert_eq!(lifecycle(p, past), Lifecycle::Idle);
    assert_eq!(p.status(past).quiet_ago, Some(IDLE_AFTER + TICK));
    p.activity.lock().unwrap().output(past);
    assert_eq!(lifecycle(p, past), Lifecycle::Active);
    let later = past + Duration::from_secs(3);
    assert_eq!(p.status(later).active_ago, Some(Duration::from_secs(3)));
    p.terminate();
}

/// With a poisoned record, a run reads as just active, never as stuck idle.
#[test]
fn a_poisoned_activity_record_reads_as_just_active() {
    let mut t = spawn(6, "sleep 5");
    let p = t.process.as_mut().unwrap();
    let now = Instant::now() + Duration::from_mins(12);
    assert_eq!(lifecycle(p, now), Lifecycle::Idle);

    let activity = Arc::clone(&p.activity);
    thread::spawn(move || {
        let _held = activity.lock().unwrap();
        panic!("poison the record");
    })
    .join()
    .unwrap_err();
    assert_eq!(
        p.status(now),
        Status {
            lifecycle: Lifecycle::Active,
            active_ago: Some(Duration::ZERO),
            quiet_ago: Some(Duration::ZERO),
            finished_ago: None,
        }
    );
    p.terminate();
}

/// Take the lifecycle and both ages from one read of the record. Rewrite the record
/// from another thread, between an idle task and one that has just resumed, while
/// reading: every status must match one of the two in full.
#[test]
fn status_never_mixes_two_records() {
    let mut t = spawn(11, "sleep 60");
    let p = t.process.as_mut().unwrap();
    let launch = Instant::now();
    let now = launch + Duration::from_mins(12);
    let idle = Activity::new(launch);
    let resumed = Activity::new(now);
    let expected = [idle, resumed].map(|record| {
        *p.activity.lock().unwrap() = record;
        p.status(now)
    });
    assert_eq!(
        expected.map(|s| (s.lifecycle, s.active_ago, s.quiet_ago)),
        [
            (Lifecycle::Idle, Some(now - launch), Some(now - launch)),
            (
                Lifecycle::Active,
                Some(Duration::ZERO),
                Some(Duration::ZERO)
            ),
        ]
    );

    let activity = Arc::clone(&p.activity);
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let stop = Arc::clone(&stop);
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                *activity.lock().unwrap() = idle;
                *activity.lock().unwrap() = resumed;
            }
        })
    };
    // The record was left as `resumed`: reading `idle` proves the writer runs.
    assert!(wait_until(Duration::from_secs(60), || lifecycle(p, now)
        == Lifecycle::Idle));
    let mixed = (0..200_000)
        .map(|_| p.status(now))
        .find(|s| !expected.contains(s));
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    assert_eq!(mixed, None);
    p.terminate();
}

/// Exit status takes precedence over elapsed quiet time.
#[test]
fn finished_lifecycle_ignores_quiet_time() {
    for (command, expected) in [("exit 0", Lifecycle::Ok), ("exit 3", Lifecycle::Failed)] {
        let mut t = spawn(6, command);
        wait_finished(&mut t);
        let p = t.process.as_mut().unwrap();
        let now = Instant::now() + Duration::from_mins(12);
        assert!(
            p.activity.lock().unwrap().idle(now),
            "premise: quiet for long enough"
        );
        let status = p.status(now);
        assert_eq!(status.lifecycle, expected);
        assert_eq!((status.active_ago, status.quiet_ago), (None, None));
        assert_eq!(status.finished_ago, p.finished.map(|f| now - f));
        p.terminate();
    }
}

#[test]
fn resize_is_reflected_in_the_grid() {
    let mut t = spawn(3, "sleep 5");
    t.process
        .as_ref()
        .unwrap()
        .resize(30, 100, Instant::now())
        .unwrap();
    assert_eq!(t.process.as_ref().unwrap().parser.lock().size(), (30, 100));
    t.process.as_mut().unwrap().terminate();
}

/// Resize an idle child that prints on SIGWINCH. The redraw reaches the screen and
/// the task is still idle, with both ages intact. The same redraw outside the window
/// makes it Active.
#[test]
fn a_redraw_reaches_the_screen_but_not_the_activity_record() {
    // Print no newline after `ready`: a tty can deliver one as a second chunk,
    // which would be recorded after the test has set the record.
    let mut t = spawn_sh(
        9,
        "trap 'printf redrawn' WINCH; printf ready; while :; do sleep 0.1; done",
    );
    let p = t.process.as_mut().unwrap();
    let on_screen = |p: &Process, text: &str| {
        wait_until(Duration::from_secs(60), || {
            p.screen_lines()[0].contains(text)
        })
    };
    assert!(on_screen(p, "ready"), "the child never started");

    // Output on the screen is already recorded, so nothing overwrites this.
    let now = Instant::now();
    let idle = Activity {
        stretch_start: now - Duration::from_hours(1),
        last_output: now - Duration::from_mins(12),
        redraw_until: None,
    };
    *p.activity.lock().unwrap() = idle;
    let before = p.status(now);
    assert_eq!(before.lifecycle, Lifecycle::Idle, "premise");

    // Date the resize an hour ahead: the window stays open however late the
    // child is scheduled.
    p.resize(30, 100, now + Duration::from_hours(1)).unwrap();
    assert!(on_screen(p, "redrawn"), "the child never redrew");
    assert_eq!(p.status(now), before);
    assert_eq!(before.quiet_ago, Some(Duration::from_mins(12)));

    // Date the next resize an hour back: its window is over when the child answers.
    p.resize(24, 80, now - Duration::from_hours(1)).unwrap();
    assert!(
        wait_until(Duration::from_secs(60), || lifecycle(p, Instant::now())
            == Lifecycle::Active),
        "output outside the window was not recorded"
    );
    p.terminate();
}

/// Open a window only when the PTY's size changes. Compare with the PTY rather than
/// the grid: the child shares the PTY and can resize it, and a resize that undoes
/// this sends a SIGWINCH.
#[test]
fn resize_to_the_same_size_opens_no_window() {
    let mut t = spawn(3, "sleep 5");
    let p = t.process.as_mut().unwrap();
    let now = Instant::now();
    let window = |p: &Process| p.activity.lock().unwrap().redraw_until;
    p.resize(24, 80, now).unwrap();
    assert_eq!(window(p), None);

    p.resize(30, 100, now).unwrap();
    assert_eq!(window(p), Some(now + REDRAW_WINDOW));

    // Sending the size again does not extend an open window either.
    let later = now + Duration::from_millis(500);
    p.resize(30, 100, later).unwrap();
    assert_eq!(window(p), Some(now + REDRAW_WINDOW));

    // Set the PTY's size without the grid's, as `stty rows 10` in the child does.
    p.master
        .resize(PtySize {
            rows: 10,
            ..p.master.get_size().unwrap()
        })
        .unwrap();
    p.resize(30, 100, later).unwrap();
    assert_eq!(window(p), Some(later + REDRAW_WINDOW));
    p.terminate();
}

/// Open the window before the PTY is resized. Hold the record so that `resize` stops
/// at the window: the child must not have seen a SIGWINCH by then.
#[test]
fn resize_opens_the_window_before_the_child_is_signalled() {
    let dir = temp("task_winch");
    let (ready, winch) = (dir.join("ready"), dir.join("winch"));
    let mut t = spawn_sh(
        10,
        &format!(
            "trap ': > {}' WINCH; : > {}; while :; do sleep 0.05; done",
            winch.display(),
            ready.display()
        ),
    );
    assert!(
        wait_until(Duration::from_secs(60), || ready.exists()),
        "the child never started"
    );
    let p = t.process.take().unwrap();
    let activity = Arc::clone(&p.activity);
    let held = activity.lock().unwrap();
    let resize = thread::spawn(move || {
        p.resize(30, 100, Instant::now()).unwrap();
        p
    });
    assert!(
        !wait_until(Duration::from_millis(500), || winch.exists()),
        "the child was signalled before the window opened"
    );
    drop(held);
    t.process = Some(resize.join().unwrap());
    assert!(
        wait_until(Duration::from_secs(60), || winch.exists()),
        "premise: the resize signals the child"
    );
    t.process.as_mut().unwrap().terminate();
}

/// The exit latch must not reap: after `finished` latches, the leader is
/// still a zombie (pid reserved, so the pgid stays valid for group
/// signals); `Drop` collects it and only then does the pid free up.
#[test]
fn exited_leader_stays_a_zombie_until_drop() {
    let mut t = spawn(4, "exit 7");
    wait_finished(&mut t);
    assert_eq!(t.process.as_ref().unwrap().exit_code, Some(7));
    let pid = Pid::from_raw(
        t.process
            .as_ref()
            .unwrap()
            .pid
            .expect("spawn always yields a pid") as i32,
    );
    // Signal 0 = existence check; a zombie still exists.
    assert!(
        kill(pid, None).is_ok(),
        "leader was reaped by the latch; the pgid reservation is gone"
    );
    drop(t);
    // The zombie was already collectible, so Drop's collect is synchronous
    // here: the pid is free immediately (barring an improbable instant
    // recycle, which would fail this assertion spuriously, not silently).
    assert!(kill(pid, None).is_err(), "Drop did not collect the zombie");
}

/// Verify the agent's PID is the task leader's under a managed launch. A literal launch
/// through a resident shell, such as tcsh or csh, runs the agent as a child without
/// replacing the shell. Direct execution is required because Claude capture and registry
/// records are validated against the leader PID.
#[test]
fn managed_launch_makes_the_agent_the_task_leader_under_any_shell() {
    let dir = temp("task_identity");
    let shell = install_resident_shell(&dir);
    let agent = dir.join("agent");
    let pid_file = dir.join("pid");
    write_executable(
        &agent,
        &format!("printf '%s' \"$$\" > '{}'", pid_file.display()),
    );
    let env = with_shell(env_here(), shell);

    let managed = Exec::Managed {
        binary: agent.clone(),
        args: Vec::new(),
    };
    let mut t = spawn_with(1, "agent", managed, &env);
    wait_finished(&mut t);
    assert_eq!(
        read_pid(&pid_file).as_raw() as u32,
        t.process.as_ref().unwrap().pid().unwrap(),
        "the agent must be the task leader with no shell in between"
    );

    std::fs::remove_file(&pid_file).unwrap();
    let typed = format!("'{}'", agent.display());
    let mut t = spawn_with(2, &typed, Exec::Literal, &env);
    wait_finished(&mut t);
    assert_ne!(
        read_pid(&pid_file).as_raw() as u32,
        t.process.as_ref().unwrap().pid().unwrap(),
        "premise: under a resident shell the literal agent is a child, not the leader"
    );
}

/// `terminate` reaches live group members after the leader exits.
#[test]
fn terminate_reaches_stragglers_after_leader_exit() {
    let dir = temp("task_straggler");
    let spid = dir.join("spid");
    // `trap '' HUP` first: the ignore is inherited by the `&` child, which
    // must survive its session leader's exit (leader death HUPs the
    // foreground group) to *be* a straggler.
    let cmd = format!("trap '' HUP; sleep 300 & echo $! > {}", spid.display());
    let mut t = spawn_sh(5, &cmd);
    wait_finished(&mut t); // leader exits as soon as the background job is up
    let straggler = read_pid(&spid);
    assert!(kill(straggler, None).is_ok(), "straggler should be alive");

    t.process.as_mut().unwrap().terminate(); // leader already finished: the group signal must still fire
    assert!(
        wait_until(Duration::from_secs(5), || kill(straggler, None).is_err()),
        "TERM after leader exit never reached the straggler"
    );
}

/// `collect` reports SIGKILL as shell exit code 137.
#[test]
fn killed_leader_latches_137_via_collect() {
    let mut t = spawn(8, "sleep 300");
    t.process.as_mut().unwrap().force_kill(); // sets kill_sent, so try_collect may reap
    assert!(
        wait_until(Duration::from_secs(5), || t
            .process
            .as_mut()
            .unwrap()
            .try_collect()),
        "KILLed leader was never collected"
    );
    assert_eq!(t.process.as_ref().unwrap().exit_code, Some(137));
}

/// Collection must retain the group reservation until escalation, including
/// when a repeated TERM request arrives after the leader has exited.
#[test]
fn exited_leader_is_collectible_only_after_kill() {
    let mut t = spawn(30, "exit 0");
    wait_finished(&mut t);
    assert!(!t.process.as_mut().unwrap().try_collect());
    t.process.as_mut().unwrap().terminate();
    let term_sent = t.process.as_ref().unwrap().term_sent.unwrap();
    t.process.as_mut().unwrap().terminate();
    assert_eq!(
        t.process.as_ref().unwrap().term_sent,
        Some(term_sent),
        "repeated TERM reset the grace"
    );
    assert!(!t.process.as_mut().unwrap().try_collect());
    assert!(
        kill(
            Pid::from_raw(t.process.as_ref().unwrap().pid.unwrap() as i32),
            None
        )
        .is_ok()
    );
    t.process.as_mut().unwrap().force_kill();
    assert!(t.process.as_mut().unwrap().try_collect());
}

/// Clamp scrollback at both ends; return to live output on input.
#[test]
fn viewport_scrolls_and_snaps_live_on_input() {
    let mut t = spawn(9, "cat");
    // Feed enough rows to create scrollback.
    for i in 0..50 {
        t.process
            .as_ref()
            .unwrap()
            .parser
            .lock()
            .process(format!("line{i}\r\n").as_bytes());
    }
    assert_eq!(t.process.as_ref().unwrap().scroll_offset(), 0);
    t.process
        .as_ref()
        .unwrap()
        .scroll_view(ScrollAction::Up(10));
    assert_eq!(t.process.as_ref().unwrap().scroll_offset(), 10);
    t.process
        .as_ref()
        .unwrap()
        .scroll_view(ScrollAction::Down(4));
    assert_eq!(t.process.as_ref().unwrap().scroll_offset(), 6);
    t.process.as_ref().unwrap().scroll_view(ScrollAction::Top);
    let top = t.process.as_ref().unwrap().scroll_offset();
    assert!(top > 0);
    assert!(
        t.process.as_ref().unwrap().screen_lines()[0].starts_with("line0"),
        "Top must show the oldest stored row, got {:?}",
        t.process.as_ref().unwrap().screen_lines()[0]
    );
    // Large upward movement clamps at the oldest row.
    t.process.as_ref().unwrap().scroll_view(ScrollAction::Live);
    t.process
        .as_ref()
        .unwrap()
        .scroll_view(ScrollAction::Up(10_000));
    assert_eq!(t.process.as_ref().unwrap().scroll_offset(), top);
    // Return the viewport to live output on input.
    t.process
        .as_ref()
        .unwrap()
        .send_input(b"x".to_vec())
        .unwrap();
    assert_eq!(t.process.as_ref().unwrap().scroll_offset(), 0);
    t.process.as_mut().unwrap().terminate();
}

/// `screen_lines` returns one entry per grid row, including a blank final row.
#[test]
fn screen_lines_yields_one_entry_per_grid_row() {
    let mut t = spawn(60, "sleep 300");
    t.process.as_ref().unwrap().parser.lock().process(b"top");
    let lines = t.process.as_ref().unwrap().screen_lines();
    // The spawn helper's grid is 24x80.
    assert_eq!(lines.len(), 24, "one entry per grid row");
    assert_eq!(lines[0], "top");
    assert_eq!(lines[23], "", "the blank bottom row keeps its slot");
    t.process.as_mut().unwrap().terminate();
}

/// The per-task writer worker delivers queued messages in FIFO order.
#[test]
fn queued_writes_reach_the_child_in_order() {
    let mut t = spawn(10, "cat");
    t.process
        .as_ref()
        .unwrap()
        .send_input(b"zqfirstqz\n".to_vec())
        .unwrap();
    t.process
        .as_ref()
        .unwrap()
        .send_input(b"zqsecondqz\n".to_vec())
        .unwrap();
    let mut contents = String::new();
    wait_until(Duration::from_secs(5), || {
        contents = t.process.as_ref().unwrap().parser.lock().contents();
        contents.contains("zqsecondqz")
    });
    let first = contents
        .find("zqfirstqz")
        .expect("first message never echoed");
    let second = contents
        .find("zqsecondqz")
        .expect("second message never echoed");
    assert!(first < second, "queued writes reordered: {contents:?}");
    t.process.as_mut().unwrap().terminate();
}

/// Test writer that accepts writes within `limit` bytes, then fails.
struct FailingWriter {
    limit: usize,
    written: usize,
}

impl Write for FailingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.written + buf.len() > self.limit {
            return Err(io::Error::other("slave side closed"));
        }
        self.written += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A write error stops delivery, not accounting: `pending` returns to
/// zero once the channel closes, including messages queued behind the
/// failure that never touch the writer.
#[test]
fn write_error_keeps_draining_the_pending_counter() {
    let (tx, rx) = channel::<Vec<u8>>();
    let pending = AtomicUsize::new(0);
    // Queue one successful write, one failure, and one discarded message.
    let msgs: [&[u8]; 3] = [b"fits", b"fails", b"queued-behind"];
    for msg in msgs {
        admit_write(&tx, &pending, msg.to_vec()).unwrap();
    }
    let total: usize = msgs.iter().map(|m| m.len()).sum();
    assert_eq!(pending.load(Ordering::Acquire), total);
    // Closing the channel lets the worker finish draining.
    drop(tx);
    let mut w = FailingWriter {
        limit: msgs[0].len(),
        written: 0,
    };
    drain_writes(rx, &mut w, &pending);
    assert_eq!(
        pending.load(Ordering::Acquire),
        0,
        "accounting must survive a dead writer"
    );
    assert_eq!(
        w.written,
        msgs[0].len(),
        "post-error messages must be discarded, not written"
    );
}

/// Input hints track mouse, alternate-screen, and DECSET 1007 modes.
#[test]
fn input_hints_track_child_modes() {
    let mut t = spawn(8, "sleep 5");
    assert_eq!(
        t.process.as_ref().unwrap().input_hints(),
        (false, false, false)
    );
    t.process
        .as_ref()
        .unwrap()
        .parser
        .lock()
        .process(b"\x1b[?1000h");
    assert_eq!(
        t.process.as_ref().unwrap().input_hints(),
        (true, false, false)
    );
    t.process
        .as_ref()
        .unwrap()
        .parser
        .lock()
        .process(b"\x1b[?1000l\x1b[?1049h");
    assert_eq!(
        t.process.as_ref().unwrap().input_hints(),
        (false, true, true)
    );
    t.process
        .as_ref()
        .unwrap()
        .parser
        .lock()
        .process(b"\x1b[?1007l");
    assert_eq!(
        t.process.as_ref().unwrap().input_hints(),
        (false, true, false)
    );
    t.process.as_mut().unwrap().terminate();
}

/// A live reader may still hold bytes that have not reached the grid, so
/// finalization waits for reader EOF even after the child exits.
#[test]
fn finalize_preview_waits_for_reader_eof() {
    let mut t = spawn_sh(20, "printf 'test result: ok\\n'");
    wait_complete(&mut t);

    // Reopen the reader gate: a thread outliving the child's exit stands in
    // for a reader still working through bytes the grid has not seen.
    let (release, parked) = channel::<()>();
    t.process.as_mut().unwrap().handle = Some(thread::spawn(move || {
        let _ = parked.recv();
    }));
    t.finalize_preview();
    assert!(
        !t.resolve_preview(Instant::now()).frozen,
        "finalization must wait for reader EOF"
    );
    t.process
        .as_ref()
        .unwrap()
        .parser
        .lock()
        .process(b"late output\r\n");

    // Dropping the sender ends the stand-in: the reader reached EOF.
    drop(release);
    assert!(
        wait_until(Duration::from_secs(60), || t
            .process
            .as_ref()
            .unwrap()
            .reader_done()),
        "the stand-in reader never stopped"
    );
    t.finalize_preview();
    let p = t.resolve_preview(Instant::now());
    assert_eq!((p.text.as_str(), p.frozen), ("late output", true));
}

/// A child that dies with a `?2026` frame still open leaves output buffered:
/// no ESU can arrive, so finalization must land the frame before resolving.
#[test]
fn finalize_preview_lands_an_open_sync_frame() {
    let mut t = spawn_sh(21, "printf '\\033[?2026htest result: ok\\n'");
    wait_complete(&mut t);
    assert!(
        !t.process
            .as_ref()
            .unwrap()
            .parser
            .lock()
            .contents()
            .contains("test result: ok"),
        "premise: the unclosed frame still buffers the final output"
    );
    t.finalize_preview();
    assert!(
        t.process
            .as_ref()
            .unwrap()
            .parser
            .lock()
            .contents()
            .contains("test result: ok")
    );
    let p = t.resolve_preview(Instant::now());
    assert_eq!((p.text.as_str(), p.frozen), ("test result: ok", true));
}

/// Primary-screen finalization re-resolves: a final line written after the last
/// resolution tick (here: after the only pre-exit resolve) still reaches the frozen
/// floor.
#[test]
fn finalize_preview_freezes_the_final_primary_line() {
    let dir = temp("task_final_primary");
    let flag = dir.join("flag");
    let cmd = format!(
        "until [ -e '{}' ]; do sleep 0.05; done; printf 'test result: ok\\n'",
        flag.display()
    );
    let mut t = spawn_sh(40, &cmd);
    // The last live resolution predates every byte of output.
    let early = t.resolve_preview(Instant::now());
    assert!(!early.frozen);
    std::fs::write(&flag, b"").unwrap();
    wait_complete(&mut t);
    t.finalize_preview();
    let p = t.resolve_preview(Instant::now());
    assert_eq!(
        (p.text.as_str(), p.source, p.frozen),
        ("test result: ok", PreviewSource::Floor, true)
    );
}

/// A resolution after 1049l but before reader EOF retains and freezes the
/// alternate-screen title when the restored primary floor is unchanged.
#[test]
fn finalize_preview_keeps_the_last_render_across_alt_teardown() {
    let dir = temp("task_final_alt");
    let teardown = dir.join("teardown");
    let exit = dir.join("exit");
    let cmd = format!(
        "printf 'prelaunch junk\\n'; \
         printf '\\033[?1049h\\033]0;working\\007app body'; \
         until [ -e '{td}' ]; do sleep 0.05; done; printf '\\033[?1049l'; \
         until [ -e '{ex}' ]; do sleep 0.05; done",
        td = teardown.display(),
        ex = exit.display()
    );
    let mut t = spawn_sh(41, &cmd);
    assert!(
        wait_until(Duration::from_secs(5), || {
            t.resolve_preview(Instant::now()).source == PreviewSource::Title
        }),
        "title never rendered"
    );
    std::fs::write(&teardown, b"").unwrap();
    assert!(
        wait_until(Duration::from_secs(60), || {
            !t.process.as_ref().unwrap().parser.lock().alternate_screen()
        }),
        "teardown never reached the grid"
    );
    // Resolve against the restored primary screen before reader EOF. The
    // demotion hold retains the alternate-screen title and mode stamp.
    assert_eq!(
        t.resolve_preview(Instant::now()).source,
        PreviewSource::Title,
        "premise: the demotion hold keeps the title rendered"
    );
    std::fs::write(&exit, b"").unwrap();
    wait_complete(&mut t);
    t.finalize_preview();
    assert_eq!(
        t.process.as_ref().unwrap().parser.lock().live_floor(),
        "prelaunch junk",
        "premise: 1049l restored the pre-launch primary screen"
    );
    let p = t.resolve_preview(Instant::now());
    assert_eq!(
        (p.text.as_str(), p.source, p.frozen),
        ("working", PreviewSource::Title, true)
    );
}

/// Alternate-screen teardown followed by primary output freezes the
/// primary line even when both are written together inside the demotion
/// hold.
#[test]
fn finalize_preview_freezes_primary_output_after_alt_teardown() {
    let dir = temp("task_final_alt_output");
    let flag = dir.join("flag");
    let cmd = format!(
        "printf 'prelaunch junk\\n'; \
         printf '\\033[?1049h\\033]0;working\\007app body'; \
         until [ -e '{}' ]; do sleep 0.05; done; \
         printf '\\033[?1049ldone\\n'",
        flag.display()
    );
    let mut t = spawn_sh(43, &cmd);
    assert!(
        wait_until(Duration::from_secs(5), || {
            t.resolve_preview(Instant::now()).source == PreviewSource::Title
        }),
        "title never rendered"
    );
    std::fs::write(&flag, b"").unwrap();
    wait_complete(&mut t);
    t.finalize_preview();
    let p = t.resolve_preview(Instant::now());
    assert_eq!(
        (p.text.as_str(), p.source, p.frozen),
        ("done", PreviewSource::Floor, true),
        "the post-teardown line must win over the stale title"
    );
}

/// End-to-end adapter path: a PTY screen resolves as a Codex anchor while
/// live and after exit. The test installs the adapter directly because the
/// child command is `printf`.
#[test]
fn summary_adapter_anchors_live_and_freezes_completion_at_exit() {
    let dir = temp("task_anchor_e2e");
    let flag = dir.join("flag");
    let cmd = format!(
        "printf '• Working (3s • esc to interrupt)\\n\\n› \\n  synth-model high · 1 in · 2 out'; \
         until [ -e '{f}' ]; do sleep 0.05; done; \
         printf '\\033[H\\033[2J• Ran echo ok\\n\\n› \\n  synth-model high · 2 in · 3 out'",
        f = flag.display()
    );
    let mut t = spawn_sh(42, &cmd);
    assert!(t.summary_adapter.is_none(), "printf selects nothing");
    t.summary_adapter = crate::harness::select("codex");
    assert!(t.summary_adapter.is_some());

    let mut live = t.resolve_preview(Instant::now());
    assert!(
        wait_until(Duration::from_secs(5), || {
            live = t.resolve_preview(Instant::now());
            live.source == PreviewSource::Anchor
        }),
        "anchor never resolved, last preview {live:?}"
    );
    assert_eq!(
        (live.text.as_str(), live.rule, live.frozen),
        ("synth-model high · Working", Some("codex:working"), false)
    );

    std::fs::write(&flag, b"").unwrap();
    wait_complete(&mut t);
    t.finalize_preview();
    let p = t.resolve_preview(Instant::now());
    assert_eq!(
        (p.text.as_str(), p.source, p.rule, p.frozen),
        (
            "synth-model high · Ran echo ok",
            PreviewSource::Anchor,
            Some("codex:ran"),
            true
        )
    );
}

/// A child's cursor-position probe is answered on the wire: the reply
/// crosses the reader thread → allowlist → writer worker → PTY, and only
/// the advertised shape arrives. The child first sends secondary DA (a
/// denied probe), then primary DA and DSR 6; it reads 11 bytes: exactly
/// primary DA (5) plus CPR (6). If the secondary-DA reply leaked, those
/// bytes would arrive first and the assertion would see `ESC[>...`.
#[test]
fn probe_replies_reach_the_child_through_the_allowlist() {
    let dir = temp("task_probe");
    let out = dir.join("out");
    // Raw-ish input: the CPR reply has no newline, so canonical mode
    // would never hand it to the child.
    let cmd = format!(
        "stty -icanon -echo min 1 time 0; printf '\\033[>c\\033[c\\033[6n'; \
         head -c 11 > {}",
        out.display()
    );
    let mut t = spawn_sh(11, &cmd);
    let mut got = Vec::new();
    wait_until(Duration::from_secs(5), || {
        got = std::fs::read(&out).unwrap_or_default();
        got.len() >= 11
    });
    assert!(
        got.starts_with(b"\x1b[?6c\x1b["),
        "child must read the primary DA reply first (no secondary-DA \
         leak); got {got:?}"
    );
    assert!(
        got.ends_with(b"R"),
        "CPR reply must follow the DA reply; got {got:?}"
    );
    t.process.as_mut().unwrap().terminate();
}
