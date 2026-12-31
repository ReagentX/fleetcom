use std::path::Path;

use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};

use super::*;
use crate::{
    harness::summary::AWAITING_APPROVAL,
    protocol::{ClipboardKind, FLEETCOM_RUNTIME_DIR, Key, Lifecycle, Mods, Preview, PreviewSource},
    testutil::{
        Scratch, here, install_fake_notifier, now_ms, read_pid, screen, sh_env, wait_until,
        write_executable,
    },
};

/// Build a supervisor with this process's launch context.
fn sup(rows: u16, cols: u16) -> Supervisor {
    let mut s = Supervisor::new(rows, cols, 2000);
    s.set_launch_context(LaunchContext::here());
    s
}

/// Build a default-size supervisor with `ctx` installed.
fn sup_ctx(ctx: LaunchContext) -> Supervisor {
    let mut s = Supervisor::new(24, 80, 2000);
    s.set_launch_context(ctx);
    s
}

/// Apply an ungrouped `Command::Spawn` of `cmd` in `cwd`.
fn spawn(s: &mut Supervisor, cmd: impl Into<String>, cwd: PathBuf) {
    s.apply(Command::Spawn {
        command: cmd.into(),
        cwd,
        group: None,
    });
}

/// Apply a `Command::Spawn` of `cmd` in `cwd` under `group`.
fn spawn_grouped(s: &mut Supervisor, cmd: impl Into<String>, cwd: PathBuf, group: &str) {
    s.apply(Command::Spawn {
        command: cmd.into(),
        cwd,
        group: Some(group.into()),
    });
}

/// Scrollback resolution applies precedence, clamping, and environment fallback.
#[test]
fn scrollback_resolution_precedence_clamp_and_fallback() {
    assert_eq!(effective_scrollback(None, None), 2000);
    assert_eq!(effective_scrollback(None, Some("500")), 500);
    assert_eq!(effective_scrollback(None, Some("0")), 0);
    assert_eq!(effective_scrollback(None, Some("999999999")), 100_000);
    assert_eq!(effective_scrollback(None, Some("garbage")), 2000);
    assert_eq!(effective_scrollback(None, Some("-5")), 2000);
    assert_eq!(effective_scrollback(Some(5000), Some("500")), 5000);
    assert_eq!(effective_scrollback(Some(999_999_999), None), 100_000);
    assert_eq!(effective_scrollback(Some(0), Some("500")), 0);
}

/// Check grouping by directory and preservation of spawn order: `a` and `c`
/// share the invocation directory; `b` runs in `/tmp`.
#[test]
fn session_config_groups_by_dir_in_spawn_order() {
    let mut s = sup(24, 80);
    spawn(&mut s, "a", here());
    spawn(&mut s, "b", PathBuf::from("/tmp"));
    spawn(&mut s, "c", here());

    let cfg = s.session_config();
    assert_eq!(
        cfg[&path::abbreviate(&here())],
        vec![SessionEntry::literal("a"), SessionEntry::literal("c")]
    );
    assert_eq!(cfg["/tmp"], vec![SessionEntry::literal("b")]);
}

/// Include each task's `m` tag and flagship mark in the recipe.
#[test]
fn session_config_carries_marks() {
    let mut s = sup(24, 80);
    spawn(&mut s, "sleep 30", here());
    spawn(&mut s, "sleep 31", here());
    let ids: Vec<u64> = snapshot(&mut s).iter().map(|t| t.id).collect();
    s.apply(Command::Tag {
        id: ids[0],
        on: true,
    });
    s.apply(Command::Flagship { id: Some(ids[1]) });

    let cfg = s.session_config();
    assert_eq!(
        cfg[&path::abbreviate(&here())],
        vec![
            SessionEntry {
                tagged: true,
                ..SessionEntry::literal("sleep 30")
            },
            SessionEntry {
                flagship: true,
                ..SessionEntry::literal("sleep 31")
            },
        ]
    );
}

/// Verify that `tick` queues only a `Tasks` snapshot when no task is watched,
/// then queues a `Screen` for the watched task after `Watch`.
#[test]
fn tick_emits_snapshot_and_watched_screen() {
    let mut s = sup(24, 80);
    spawn(&mut s, "sleep 30", here());

    // Discard `Spawned`; this test isolates events queued by `tick`.
    let _ = s.drain();
    s.tick();
    let evs = s.drain();
    assert_eq!(evs.len(), 1, "only a Tasks snapshot while unwatched");
    let id = match &evs[0] {
        Event::Tasks(v) => {
            assert_eq!(v.len(), 1);
            v[0].id
        }
        _ => panic!("expected a Tasks snapshot"),
    };

    s.apply(Command::Watch {
        id: Some(id),
        attached: true,
    });
    s.tick();
    let evs = s.drain();
    assert!(evs.iter().any(|e| matches!(e, Event::Tasks(_))));
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::Screen(sv) if sv.id == id)),
        "watching a task should stream its Screen"
    );
}

/// Verify that the supervisor sends a watched task's screen only after it changes.
#[test]
fn watched_screen_not_resent_when_unchanged() {
    let mut s = sup(24, 80);
    spawn(&mut s, "sleep 30", here());
    // Settle: let the silent shell finish any startup writes so the screen
    // stabilizes before we assert nothing changes.
    let mut id = 0;
    for _ in 0..5 {
        id = first_id(&mut s);
        std::thread::sleep(Duration::from_millis(20));
    }

    watch(&mut s, id);
    assert!(
        screen_sent(&mut s),
        "first watched tick sends a full screen"
    );
    // The screen is now stable; further ticks must not re-send it.
    assert!(!screen_sent(&mut s), "unchanged screen must not be resent");
}

/// Verify that toggling DECSET 1007 queues a `Screen` event even when the
/// rendered contents do not change.
#[test]
fn decset_1007_flip_resends_watched_screen() {
    let dir = scratch("flip_1007");
    let ready = dir.join("ready");
    let flag = dir.join("flag");
    let mut s = sup(24, 80);
    // Enter the alternate screen, then disable DECSET 1007 when signaled.
    let cmd = format!(
        "printf '\\033[?1049h'; touch {r}; until [ -e {f} ]; do sleep 0.05; done; \
             printf '\\033[?1007l'; sleep 30",
        r = ready.display(),
        f = flag.display()
    );
    let id = spawn_ready(&mut s, cmd, here(), &ready);
    watch(&mut s, id);

    // Wait for the initial alternate-scroll state.
    let open = wait_until(Duration::from_secs(5), || {
        s.tick();
        s.drain()
            .iter()
            .any(|e| matches!(e, Event::Screen(sv) if sv.alt_screen && sv.alt_scroll))
    });
    assert!(open, "the gate-open screen never arrived");

    std::fs::write(&flag, b"").unwrap();
    let closed = wait_until(Duration::from_secs(5), || {
        s.tick();
        s.drain()
            .iter()
            .any(|e| matches!(e, Event::Screen(sv) if sv.alt_screen && !sv.alt_scroll))
    });
    assert!(closed, "the ?1007l flip never re-sent the screen");
}

/// Verify that a periodic tick flushes an expired synchronized update after the
/// child stops producing output.
#[test]
fn tick_flushes_a_stalled_sync_update() {
    let mut s = sup(24, 80);
    spawn(
        &mut s,
        "printf 'begin\\033[?2026hstalled'; sleep 30",
        here(),
    );
    let mut preview = String::new();
    wait_until(Duration::from_secs(5), || {
        preview = snapshot(&mut s)[0].preview.text.clone();
        preview.contains("stalled")
    });
    assert!(
        preview.contains("stalled"),
        "the stalled sync frame never flushed; preview: {preview:?}"
    );
}

/// Forward attached-task clipboard stores in arrival order.
#[test]
fn watched_task_clipboard_stores_are_forwarded() {
    let dir = scratch("clip_fwd");
    let ready = dir.join("ready");
    let flag = dir.join("flag");
    let mut s = sup(24, 80);
    let cmd = format!(
        "touch {r}; until [ -e {f} ]; do sleep 0.05; done; \
         printf '\\033]52;c;aGVsbG8=\\007\\033]52;p;cHJp\\007\\033]52;s;d29ybGQ=\\007'; sleep 30",
        r = ready.display(),
        f = flag.display()
    );
    let id = spawn_ready(&mut s, cmd, here(), &ready);
    watch(&mut s, id);
    std::fs::write(&flag, b"").unwrap();

    let mut copies = Vec::new();
    let ok = wait_until(Duration::from_secs(5), || {
        s.tick();
        copies.extend(s.drain().into_iter().filter_map(|e| match e {
            Event::ClipboardCopy { id, kind, text } => Some((id, kind, text)),
            _ => None,
        }));
        copies.len() >= 3
    });
    assert!(ok, "the clipboard stores never arrived; got {copies:?}");
    // Each selector is forwarded as its matching protocol kind.
    assert_eq!(
        copies,
        vec![
            (id, ClipboardKind::Clipboard, "hello".to_string()),
            (id, ClipboardKind::Primary, "pri".to_string()),
            (id, ClipboardKind::Selection, "world".to_string()),
        ]
    );
}

/// Starting a watch discards stores captured before the watch.
#[test]
fn watch_purges_stores_captured_before_the_watch() {
    let mut s = sup(24, 80);
    // The marker follows the store and confirms that both were parsed.
    spawn(
        &mut s,
        "printf '\\033]52;c;c3RhbGU=\\007MARKER'; sleep 30",
        here(),
    );
    assert!(
        wait_until(Duration::from_secs(5), || grid_shows(&s, "MARKER")),
        "the marker never reached the grid"
    );

    let id = s.tasks[0].id;
    watch(&mut s, id);
    assert!(
        ticks_without_copies(
            &mut s,
            "a store captured before the watch must not fire after it"
        ),
        "watching the task should stream its screen"
    );
}

/// Stores from an unwatched task are discarded instead of deferred.
#[test]
fn backgrounded_clipboard_store_is_discarded_not_deferred() {
    let mut s = sup(24, 80);
    // The marker follows the store and confirms that both were parsed.
    spawn(
        &mut s,
        "printf '\\033]52;c;c3RhbGU=\\007COPIED'; sleep 30",
        here(),
    );
    let mut id = 0;
    let parsed = wait_until(Duration::from_secs(5), || {
        s.tick();
        let mut seen = false;
        for e in s.drain() {
            match e {
                Event::Tasks(v) => {
                    if let Some(t) = v.first() {
                        id = t.id;
                        seen = t.preview.text.contains("COPIED");
                    }
                }
                Event::ClipboardCopy { .. } => {
                    panic!("an unwatched task's store must not be forwarded")
                }
                _ => {}
            }
        }
        seen
    });
    assert!(parsed, "the marker never reached the grid");
    // Run one more tick to drain a store parsed after the preceding drain.
    s.tick();
    let _ = s.drain();

    watch(&mut s, id);
    assert!(
        ticks_without_copies(
            &mut s,
            "a store buffered while backgrounded must never fire on watch"
        ),
        "watching the task should stream its screen"
    );
}

/// Peeked stores are discarded, while stores captured after attachment forward.
#[test]
fn peeked_stores_never_forward_and_die_at_the_attach_transition() {
    let dir = scratch("clip_peek");
    let ready = dir.join("ready");
    let flag1 = dir.join("flag1");
    let flag2 = dir.join("flag2");
    let flag3 = dir.join("flag3");
    let mut s = sup(24, 80);
    // Each marker follows its store and confirms that both were parsed.
    let cmd = format!(
        "touch {r}; until [ -e {f1} ]; do sleep 0.05; done; \
         printf '\\033]52;c;cGVlazE=\\007M1'; \
         until [ -e {f2} ]; do sleep 0.05; done; \
         printf '\\033]52;c;cGVlazI=\\007M2'; \
         until [ -e {f3} ]; do sleep 0.05; done; \
         printf '\\033]52;c;cG9zdA==\\007M3'; sleep 30",
        r = ready.display(),
        f1 = flag1.display(),
        f2 = flag2.display(),
        f3 = flag3.display()
    );
    let id = spawn_ready(&mut s, cmd, here(), &ready);
    s.apply(Command::Watch {
        id: Some(id),
        attached: false,
    });

    // A store drained during peek is not forwarded.
    std::fs::write(&flag1, b"").unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || grid_shows(&s, "M1")),
        "the first marker never reached the grid"
    );
    assert!(
        ticks_without_copies(&mut s, "a peeked task's store must never forward"),
        "peeking the task should still stream its screen"
    );

    // A buffered peek store is discarded when the same task becomes attached.
    std::fs::write(&flag2, b"").unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || grid_shows(&s, "M2")),
        "the second marker never reached the grid"
    );
    watch(&mut s, id);
    ticks_without_copies(
        &mut s,
        "a store captured during peek must not fire after attach",
    );

    // A store captured after attachment is forwarded.
    std::fs::write(&flag3, b"").unwrap();
    let mut copies = Vec::new();
    let ok = wait_until(Duration::from_secs(5), || {
        s.tick();
        copies.extend(s.drain().into_iter().filter_map(|e| match e {
            Event::ClipboardCopy { id, kind, text } => Some((id, kind, text)),
            _ => None,
        }));
        !copies.is_empty()
    });
    assert!(ok, "the post-attach store never arrived");
    assert_eq!(
        copies,
        vec![(id, ClipboardKind::Clipboard, "post".to_string())]
    );
}

/// An oversized store produces a status notice instead of a clipboard event.
#[test]
fn oversized_watched_store_yields_notice_and_no_copy() {
    let dir = scratch("clip_oversize");
    let ready = dir.join("ready");
    let flag = dir.join("flag");
    let mut s = sup(24, 80);
    // Generate a 3 MiB decoded payload without placing it in the command string.
    let cmd = format!(
        "touch {r}; until [ -e {f} ]; do sleep 0.05; done; \
         printf '\\033]52;c;'; \
         dd if=/dev/zero bs=1024 count=3072 2>/dev/null | base64 | tr -d '\\n'; \
         printf '\\007'; sleep 30",
        r = ready.display(),
        f = flag.display()
    );
    let id = spawn_ready(&mut s, cmd, here(), &ready);
    watch(&mut s, id);
    std::fs::write(&flag, b"").unwrap();

    let mut notice = None;
    let ok = wait_until(Duration::from_secs(10), || {
        s.tick();
        for e in s.drain() {
            match e {
                Event::ClipboardCopy { .. } => {
                    panic!("an over-cap store must be dropped, not forwarded")
                }
                Event::Status(msg) => notice = Some(msg),
                _ => {}
            }
        }
        notice.is_some()
    });
    assert!(ok, "the oversized-store notice never arrived");
    assert_eq!(
        notice.as_deref(),
        Some("clipboard copy dropped: 3 MiB exceeds the 1 MiB limit")
    );
}

/// Create a `sup_<tag>`-prefixed scratch directory for the test's config root,
/// stub binaries, and marker files.
fn scratch(tag: &str) -> Scratch {
    crate::testutil::temp(&format!("sup_{tag}"))
}

/// Spawn `command` and wait for its `ready` marker before sending signals or
/// changing clipboard and DECSET gates.
fn spawn_ready(s: &mut Supervisor, command: String, cwd: PathBuf, ready: &Path) -> u64 {
    spawn(s, command, cwd);
    assert!(
        wait_until(Duration::from_secs(5), || ready.exists()),
        "task never signalled ready"
    );
    first_id(s)
}

/// Tick once and return the `Tasks` snapshot it queues, discarding every
/// other event.
fn snapshot(s: &mut Supervisor) -> Vec<TaskView> {
    s.tick();
    s.drain()
        .into_iter()
        .find_map(|e| match e {
            Event::Tasks(v) => Some(v),
            _ => None,
        })
        .expect("expected a Tasks snapshot")
}

/// Tick once and return the first task id from the snapshot.
fn first_id(s: &mut Supervisor) -> u64 {
    snapshot(s)[0].id
}

/// Tick once and return task `id` from the snapshot.
fn view_of(s: &mut Supervisor, id: u64) -> TaskView {
    snapshot(s)
        .into_iter()
        .find(|t| t.id == id)
        .unwrap_or_else(|| panic!("task {id} missing from the snapshot"))
}

/// Tick once and report whether a `Screen` event was queued.
fn screen_sent(s: &mut Supervisor) -> bool {
    s.tick();
    s.drain().iter().any(|e| matches!(e, Event::Screen(_)))
}

/// Apply an attached `Watch` of `id`.
fn watch(s: &mut Supervisor, id: u64) {
    s.apply(Command::Watch {
        id: Some(id),
        attached: true,
    });
}

/// Tick three times, panicking with `why` on any `ClipboardCopy`; report
/// whether a `Screen` arrived meanwhile.
fn ticks_without_copies(s: &mut Supervisor, why: &str) -> bool {
    let mut saw_screen = false;
    for _ in 0..3 {
        s.tick();
        for e in s.drain() {
            match e {
                Event::ClipboardCopy { .. } => panic!("{why}"),
                Event::Screen(_) => saw_screen = true,
                _ => {}
            }
        }
    }
    saw_screen
}

/// Search the first task's formatted grid for `marker`.
fn grid_shows(s: &Supervisor, marker: &str) -> bool {
    s.tasks.first().is_some_and(|t| {
        let (formatted, _, _) = t.process.as_ref().unwrap().formatted();
        String::from_utf8_lossy(&formatted).contains(marker)
    })
}

/// Build a short-grid supervisor with one watched task in retained history.
/// `seq 1 200` overflows six rows at once.
fn scrolled_task() -> (Supervisor, u64) {
    let mut s = sup(6, 80);
    spawn(&mut s, "seq 1 200; sleep 30", here());
    let id = first_id(&mut s);
    watch(&mut s, id);
    // Retry until output has produced retained history.
    let scrolled = wait_until(Duration::from_secs(5), || {
        s.tick();
        let _ = s.drain();
        s.apply(Command::Scrollback {
            id,
            action: ScrollAction::Up(3),
        });
        s.tasks[0].process.as_ref().unwrap().scroll_offset() > 0
    });
    assert!(scrolled, "the task never accrued scrollback");
    (s, id)
}

/// Launch context with `FLEETCOM_CONFIG_DIR` and optional environment entries.
fn config_ctx(config: &Path, cwd: PathBuf, extra: &[(&str, &str)]) -> LaunchContext {
    let mut env: Vec<(std::ffi::OsString, std::ffi::OsString)> = vec![(
        "FLEETCOM_CONFIG_DIR".into(),
        config.as_os_str().to_os_string(),
    )];
    for (k, v) in extra {
        env.push(((*k).into(), (*v).into()));
    }
    LaunchContext { env, cwd }
}

/// Poll ticks until the task's lifecycle satisfies `pred`, or fail.
fn wait_for_lifecycle(s: &mut Supervisor, id: u64, pred: impl Fn(Lifecycle) -> bool) {
    let ok = wait_until(Duration::from_secs(5), || {
        s.tick();
        s.drain().iter().any(|e| {
            matches!(e, Event::Tasks(v)
                if v.iter().any(|t| t.id == id && pred(t.lifecycle)))
        })
    });
    assert!(ok, "task {id} never reached the expected lifecycle");
}

/// Send the ages that fit the state. While a task prints steadily, its stretch grows
/// and its quiet time does not. After exit, send only the exit age.
#[test]
fn snapshot_ages_follow_the_lifecycle() {
    let dir = scratch("ages");
    let stop = dir.join("stop");
    let mut s = sup(24, 80);
    spawn(
        &mut s,
        format!(
            "until test -e {}; do printf x; sleep 0.05; done",
            stop.display()
        ),
        dir.to_path_buf(),
    );
    let id = first_id(&mut s);
    let mut v = view_of(&mut s, id);
    assert!(
        wait_until(Duration::from_secs(60), || {
            v = view_of(&mut s, id);
            v.active_ago
                .zip(v.quiet_ago)
                .is_some_and(|(active, quiet)| active > quiet + Duration::from_millis(500))
        }),
        "the stretch never outgrew the quiet time: {v:?}"
    );
    assert_eq!(v.lifecycle, Lifecycle::Active);
    assert_eq!(v.finished_ago, None);

    std::fs::write(&stop, "").unwrap();
    wait_for_lifecycle(&mut s, id, |l| l == Lifecycle::Ok);
    let v = view_of(&mut s, id);
    assert_eq!((v.active_ago, v.quiet_ago), (None, None));
    assert!(v.finished_ago.is_some());
}

/// `Kill` delivers SIGTERM first: a trap handler gets to run and exit
/// cleanly. SIGKILL-first would never execute the trap, so the marker file
/// plus the `Ok` lifecycle is proof of TERM-before-KILL.
#[test]
fn kill_delivers_term_before_kill() {
    let dir = scratch("term_first");
    let (ready, trapped) = (dir.join("ready"), dir.join("trapped"));
    let mut s = sup(24, 80);
    let id = spawn_ready(
        &mut s,
        format!(
            "trap 'echo t > {t}; exit 0' TERM; echo r > {r}; while :; do sleep 0.1; done",
            t = trapped.display(),
            r = ready.display()
        ),
        dir.to_path_buf(),
        &ready,
    );
    s.apply(Command::Kill { id });
    wait_for_lifecycle(&mut s, id, |l| l == Lifecycle::Ok);
    assert!(trapped.exists(), "the TERM trap never ran");
}

/// A task that ignores SIGTERM is `SIGKILLed` once the grace elapses, via the
/// reap-driven escalation. `Kill` must never leave an immortal task.
#[test]
fn term_ignoring_task_escalates_to_kill() {
    let dir = scratch("escalate");
    let ready = dir.join("ready");
    let mut s = sup(24, 80);
    s.set_kill_grace(Duration::from_millis(150));
    let id = spawn_ready(
        &mut s,
        format!(
            "trap '' TERM; echo r > {r}; while :; do sleep 0.1; done",
            r = ready.display()
        ),
        dir.to_path_buf(),
        &ready,
    );
    s.apply(Command::Kill { id });
    wait_for_lifecycle(&mut s, id, |l| l == Lifecycle::Failed);
}

/// Leader exit does not shorten shutdown's grace, even for ordinary tasks.
#[test]
fn shutdown_waits_the_grace_when_tasks_respect_term() {
    let mut s = sup(24, 80);
    s.set_kill_grace(Duration::from_millis(200));
    spawn(&mut s, "sleep 300", here());
    let t0 = Instant::now();
    s.apply(Command::Shutdown);
    assert!(
        t0.elapsed() >= Duration::from_millis(200),
        "shutdown skipped the grace for a TERM-respecting task"
    );
    assert!(snapshot(&mut s).is_empty());
}

/// A blocked PTY write runs off the core thread, so shutdown remains bounded
/// when a child does not read stdin.
#[test]
fn shutdown_survives_a_child_that_never_reads_stdin() {
    let mut s = sup(24, 80);
    s.set_kill_grace(Duration::from_millis(200));
    spawn(&mut s, "sleep 300", here());
    let id = first_id(&mut s);
    // Newline-terminated input fills the canonical-mode PTY queue and
    // blocks the writer worker while the child is not reading.
    s.apply(Command::Paste {
        id,
        bytes: b"x\n".repeat(1 << 19),
    });
    let t0 = Instant::now();
    s.apply(Command::Shutdown);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "shutdown blocked behind a PTY write to a non-reading child"
    );
    assert!(snapshot(&mut s).is_empty());
}

/// A message that would exceed the writer-queue limit is refused whole,
/// reported with the task ID and size, and does not block the supervisor.
#[test]
fn overfull_writer_queue_refuses_message_with_notice() {
    let mut s = sup(24, 80);
    s.set_kill_grace(Duration::from_millis(200));
    spawn(&mut s, "sleep 300", here());
    let id = first_id(&mut s);
    // Unbracketed paste converts LF to CR; the PTY's ICRNL restores LF and
    // fills the canonical queue while the child does not read.
    let big = b"x\n".repeat(4 << 20);
    s.apply(Command::Paste {
        id,
        bytes: big.clone(),
    });
    s.apply(Command::Paste {
        id,
        bytes: big.clone(),
    });
    s.apply(Command::Paste { id, bytes: big });
    let evs = s.drain();
    assert!(
        evs.iter().any(|e| matches!(e, Event::Status(m)
                if m.contains(&format!("task {id}")) && m.contains("8 MiB"))),
        "no refusal notice for the overflowing message; got {evs:?}"
    );
    // Shutdown remains bounded after the refusal.
    let t0 = Instant::now();
    s.apply(Command::Shutdown);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "supervisor wedged after a writer-queue refusal"
    );
}

/// TERM-ignoring tasks share one grace; shutdown never waits per task.
#[test]
fn shutdown_is_bounded_by_grace() {
    let dir = scratch("shutdown_bound");
    let mut s = sup(24, 80);
    s.set_kill_grace(Duration::from_millis(200));
    for i in 0..8 {
        let ready = dir.join(format!("ready_{i}"));
        spawn_ready(
            &mut s,
            format!("trap '' TERM; echo r > {}; exec sleep 300", ready.display()),
            dir.to_path_buf(),
            &ready,
        );
    }
    let t0 = Instant::now();
    s.apply(Command::Shutdown);
    let elapsed = t0.elapsed();
    assert!(
        elapsed >= Duration::from_millis(200) && elapsed < Duration::from_secs(1),
        "shutdown took {elapsed:?}: eight tasks must share the 200 ms grace"
    );
    assert!(snapshot(&mut s).is_empty());
}

/// `clear_watch` (the client-disconnect path) must stop the `Screen` stream
/// and reset the send-on-change fingerprint, so a later re-watch gets a
/// fresh full screen instead of being skipped as "unchanged".
#[test]
fn clear_watch_stops_screen_stream_and_resets_dedup() {
    let mut s = sup(24, 80);
    spawn(&mut s, "sleep 30", here());
    let id = first_id(&mut s);

    watch(&mut s, id);
    assert!(screen_sent(&mut s), "watching should stream a Screen");

    // Disconnect: no client is watching anymore.
    s.clear_watch();
    assert!(
        !screen_sent(&mut s),
        "a disconnected client's watch must not keep streaming"
    );

    // A new client watching the same task gets a full screen at once, even
    // though the screen bytes haven't changed since the last send.
    watch(&mut s, id);
    assert!(
        screen_sent(&mut s),
        "re-watch after clear_watch must resend the full screen"
    );
}

/// `clear_watch` restores the watched task's live viewport.
#[test]
fn clear_watch_snaps_the_watched_task_live() {
    let (mut s, _) = scrolled_task();
    s.clear_watch();
    assert_eq!(
        s.tasks[0].process.as_ref().unwrap().scroll_offset(),
        0,
        "disconnect must return the watched task's viewport to live"
    );
}

/// `Restart`'s contract: a finished task reruns in place (same id, tag
/// carried over), and the command really re-executes (the marker file
/// gains one line per run).
#[test]
fn rerun_replaces_finished_task_in_place() {
    let dir = scratch("rerun");
    let marker = dir.join("marker");
    let mut s = sup(24, 80);
    spawn(
        &mut s,
        format!("echo run >> {}", marker.display()),
        dir.to_path_buf(),
    );
    let id = first_id(&mut s);
    s.apply(Command::Tag { id, on: true });
    wait_for_lifecycle(&mut s, id, |l| l == Lifecycle::Ok);

    s.apply(Command::Restart { id });
    wait_for_lifecycle(&mut s, id, |l| l == Lifecycle::Ok);
    let runs = std::fs::read_to_string(&marker).unwrap().lines().count();
    assert_eq!(runs, 2, "rerun must re-execute the command");
    assert!(view_of(&mut s, id).tagged, "rerun must carry the tag over");
}

/// Check whitespace trimming, exact-case `Unassigned` reservation, and case
/// preservation for group labels. The label tests cover the remaining rules.
#[test]
fn group_names_normalize_at_the_boundary() {
    let n = |s: &str| normalize_group(Some(s.to_string()));
    assert_eq!(normalize_group(None), None);
    assert_eq!(n("  backend  "), Some("backend".into()));
    // The reserved section label maps to unassigned.
    assert_eq!(n("Unassigned"), None);
    assert_eq!(n("  Unassigned  "), None);
    // Matching is case-sensitive.
    assert_eq!(n("unassigned"), Some("unassigned".into()));
    assert_eq!(n("UNASSIGNED"), Some("UNASSIGNED".into()));
    assert_eq!(n("Api"), Some("Api".into()));
}

/// Display names remove controls, trim whitespace, and retain at most 64
/// Unicode scalar values. Empty names clear; `Unassigned` remains valid.
#[test]
fn display_names_normalize_at_the_boundary() {
    let n = |s: &str| normalize_label(Some(s.to_string()));
    assert_eq!(normalize_label(None), None);
    // Controls are removed while printable text remains.
    assert_eq!(n("\x1b[31mapi\x07"), Some("[31mapi".into()));
    assert_eq!(n("  backend  "), Some("backend".into()));
    // Control-only names become unnamed.
    assert_eq!(n(" \t \x1b \x7f \u{9b} "), None);
    assert_eq!(n(""), None);
    // The cap counts chars, not bytes: 80 two-byte chars keep exactly 64.
    assert_eq!(n(&"\u{e9}".repeat(80)), Some("\u{e9}".repeat(64)));
    // The cap applies after the trim, so padding spends none of it.
    assert_eq!(n(&format!("  {}  ", "x".repeat(64))), Some("x".repeat(64)));
    // The group picker's reserved label is a legal display name.
    assert_eq!(n("Unassigned"), Some("Unassigned".into()));
}

/// Normalize assignments on `SetGroup`; clear with `None` and ignore unknown task IDs.
#[test]
fn set_group_round_trips_and_clears() {
    let mut s = sup(24, 80);
    spawn(&mut s, "sleep 30", here());
    let id = first_id(&mut s);
    s.apply(Command::SetGroup {
        id,
        group: Some("  api  ".into()),
    });
    assert_eq!(view_of(&mut s, id).group, Some("api".into()));

    s.apply(Command::SetGroup { id, group: None });
    assert_eq!(view_of(&mut s, id).group, None);

    // Unknown id: no panic, no event, no state change.
    s.apply(Command::SetGroup {
        id: 999,
        group: Some("ghost".into()),
    });
    assert!(s.drain().is_empty(), "unknown-id SetGroup must stay silent");
    assert_eq!(view_of(&mut s, id).group, None);
}

/// Normalize assignments on `SetName`; retain the literal `Unassigned` (unlike groups),
/// clear with `None`, and ignore unknown task IDs.
#[test]
fn set_name_round_trips_and_clears() {
    let mut s = sup(24, 80);
    spawn(&mut s, "sleep 30", here());
    let id = first_id(&mut s);
    s.apply(Command::SetName {
        id,
        name: Some("  api \x1b[2J ".into()),
    });
    assert_eq!(view_of(&mut s, id).name, Some("api [2J".into()));

    // The group picker's reserved label has no meaning for names.
    s.apply(Command::SetName {
        id,
        name: Some("Unassigned".into()),
    });
    assert_eq!(view_of(&mut s, id).name, Some("Unassigned".into()));

    s.apply(Command::SetName { id, name: None });
    assert_eq!(view_of(&mut s, id).name, None);

    // Unknown id: no panic, no event, no state change.
    s.apply(Command::SetName {
        id: 999,
        name: Some("ghost".into()),
    });
    assert!(s.drain().is_empty(), "unknown-id SetName must stay silent");
    assert_eq!(view_of(&mut s, id).name, None);
}

/// Killing an unknown id does not signal a live task.
#[test]
fn kill_with_an_unknown_id_leaves_the_live_task_alone() {
    let mut s = sup(24, 80);
    spawn(&mut s, "sleep 30", here());
    let id = first_id(&mut s);
    let before = view_of(&mut s, id).lifecycle;

    s.apply(Command::Kill { id: 999 });
    assert!(s.drain().is_empty(), "unknown-id Kill must stay silent");
    assert!(
        !s.tasks[0]
            .process
            .as_ref()
            .unwrap()
            .overdue(Instant::now(), Duration::ZERO),
        "unknown-id Kill must not signal the live task"
    );
    assert_eq!(view_of(&mut s, id).lifecycle, before);
}

/// Tagging an unknown id does not change a live task's tag.
#[test]
fn tag_with_an_unknown_id_leaves_the_live_task_alone() {
    let mut s = sup(24, 80);
    spawn(&mut s, "sleep 30", here());
    let id = first_id(&mut s);
    s.apply(Command::Tag { id, on: true });
    assert!(view_of(&mut s, id).tagged);

    s.apply(Command::Tag { id: 999, on: false });
    assert!(s.drain().is_empty(), "unknown-id Tag must stay silent");
    assert!(
        view_of(&mut s, id).tagged,
        "unknown-id Tag must not clear the live task's flag"
    );
}

/// Scrolling an unknown id does not change a live task's viewport.
#[test]
fn scrollback_with_an_unknown_id_leaves_the_live_task_alone() {
    let (mut s, _) = scrolled_task();
    let offset = s.tasks[0].process.as_ref().unwrap().scroll_offset();

    s.apply(Command::Scrollback {
        id: 999,
        action: ScrollAction::Live,
    });
    assert!(
        s.drain().is_empty(),
        "unknown-id Scrollback must stay silent"
    );
    assert_eq!(
        s.tasks[0].process.as_ref().unwrap().scroll_offset(),
        offset,
        "unknown-id Scrollback must not snap the live task's viewport"
    );
}

/// Spawned tasks expose their normalized initial group in the first snapshot.
#[test]
fn spawn_carries_a_normalized_group_from_birth() {
    let mut s = sup(24, 80);
    spawn_grouped(&mut s, "sleep 30", here(), "  ui\x1b[2J  ");
    assert_eq!(snapshot(&mut s)[0].group.as_deref(), Some("ui[2J"));
}

/// Rerun preserves the task's group and tag.
#[test]
fn rerun_carries_the_group_over() {
    let mut s = sup(24, 80);
    spawn_grouped(&mut s, "true", here(), "infra");
    let id = first_id(&mut s);
    wait_for_lifecycle(&mut s, id, |l| l == Lifecycle::Ok);

    s.apply(Command::Restart { id });
    wait_for_lifecycle(&mut s, id, |l| l == Lifecycle::Ok);
    assert_eq!(
        view_of(&mut s, id).group.as_deref(),
        Some("infra"),
        "rerun must carry the group over"
    );
}

/// Rerun preserves the task's name.
#[test]
fn rerun_carries_the_name_over() {
    let mut s = sup(24, 80);
    spawn(&mut s, "true", here());
    let id = first_id(&mut s);
    s.apply(Command::SetName {
        id,
        name: Some("smoke".into()),
    });
    wait_for_lifecycle(&mut s, id, |l| l == Lifecycle::Ok);

    s.apply(Command::Restart { id });
    wait_for_lifecycle(&mut s, id, |l| l == Lifecycle::Ok);
    assert_eq!(
        view_of(&mut s, id).name.as_deref(),
        Some("smoke"),
        "rerun must carry the name over"
    );
}

/// `Restart` never kills: a running task is refused with a status notice
/// and keeps running. An unknown id gets a notice too, not a panic.
#[test]
fn rerun_refuses_running_task_and_unknown_id() {
    let mut s = sup(24, 80);
    spawn(&mut s, "sleep 30", here());
    let id = first_id(&mut s);

    s.apply(Command::Restart { id });
    assert!(
        s.drain()
            .iter()
            .any(|e| matches!(e, Event::Status(m) if m.contains("still running"))),
        "a running task must be refused"
    );
    assert!(
        matches!(
            view_of(&mut s, id).lifecycle,
            Lifecycle::Active | Lifecycle::Idle
        ),
        "the refused task must keep running"
    );

    s.apply(Command::Restart { id: 999 });
    assert!(
        s.drain()
            .iter()
            .any(|e| matches!(e, Event::Status(m) if m.contains("no task"))),
    );
}

/// Rerunning the watched task must resend a full `Screen` on the next
/// tick. Both runs of a silent command leave a byte-identical blank
/// screen, so only the fingerprint reset makes this pass: without it the
/// fresh screen would be skipped as "unchanged".
#[test]
fn rerun_watched_task_resends_screen() {
    let mut s = sup(24, 80);
    spawn(&mut s, "true", here());
    let id = first_id(&mut s);
    wait_for_lifecycle(&mut s, id, |l| l == Lifecycle::Ok);

    watch(&mut s, id);
    assert!(
        screen_sent(&mut s),
        "first watched tick sends a full screen"
    );

    s.apply(Command::Restart { id });
    assert!(
        screen_sent(&mut s),
        "rerun of the watched task must resend the screen"
    );
}

/// Resize clamps each dimension and the total grid area.
#[test]
fn resize_clamps_hostile_dimensions() {
    let mut s = sup(24, 80);
    spawn(&mut s, "sleep 30", here());
    s.apply(Command::Resize { rows: 0, cols: 0 });
    s.tick(); // exercises the resized grid (snapshot + screen): no panic
    let _ = s.drain();
    assert_eq!((s.rows, s.cols), (1, 1), "zero dims clamp to the floor");

    s.apply(Command::Resize {
        rows: u16::MAX,
        cols: u16::MAX,
    });
    s.tick(); // clamped to the area bound, not u16::MAX² cells: no OOM
    let _ = s.drain();
    assert!(s.rows >= 1 && s.rows <= MAX_DIM);
    assert!(s.cols >= 1 && s.cols <= MAX_DIM);
    assert!(
        u32::from(s.rows) * u32::from(s.cols) <= MAX_CELLS,
        "accepted geometry {}x{} exceeds MAX_CELLS ({MAX_CELLS}): its \
             worst-case Screen frame would not fit MAX_FRAME",
        s.rows,
        s.cols,
    );

    // An over-area resize preserves rows and reduces columns.
    s.apply(Command::Resize {
        rows: MAX_DIM,
        cols: MAX_DIM,
    });
    assert_eq!(u32::from(s.rows), u32::from(MAX_DIM));
    assert_eq!(u32::from(s.cols), MAX_CELLS / u32::from(MAX_DIM));

    // In-range geometry remains unchanged.
    s.apply(Command::Resize {
        rows: 67,
        cols: 302,
    });
    assert_eq!((s.rows, s.cols), (67, 302));
}

/// The densest geometry-bounded `Screen` payload fits `MAX_FRAME` with a
/// 25% reserve. Each cell uses tab emission and alternating full SGR state
/// across `MAX_CELLS` cells and `MAX_DIM` rows. Per-cell zero-width extras
/// are unbounded by geometry and handled by the oversized-event check.
#[test]
fn worst_case_screen_frame_fits_max_frame() {
    use std::fmt::Write as _;

    use alacritty_terminal::index::{Column, Line};

    use crate::{
        ansi,
        frame::{KIND_SCREEN, MAX_FRAME},
        protocol::{ScreenView, encode_event},
        testutil::parse_term,
    };

    // Alternate complete SGR states so every cell emits all style and
    // color fields; `4:5` is the longest underline parameter.
    const SGR_A: &str =
        "\x1b[0;1;2;3;4:5;7;8;9;38;2;255;254;253;48;2;252;251;250;58;2;249;248;247m";
    const SGR_B: &str =
        "\x1b[0;1;2;3;4:5;7;8;9;38;2;155;154;153;48;2;152;151;150;58;2;149;148;147m";

    let rows = usize::from(MAX_DIM);
    let cols = (MAX_CELLS / u32::from(MAX_DIM)) as usize;
    assert_eq!(rows * cols, MAX_CELLS as usize, "geometry covers the bound");

    // Write a styled space, then replace its character with a tab while
    // preserving its attributes.
    let mut input = String::with_capacity(rows * cols * 100);
    for row in 1..=rows {
        for col in 1..=cols {
            let sgr = if (row * cols + col).is_multiple_of(2) {
                SGR_A
            } else {
                SGR_B
            };
            let _ = write!(input, "\x1b[{row};{col}H{sgr} \x1b[{row};{col}H\t");
        }
    }

    let term = parse_term(input.as_bytes(), rows, cols);

    // Confirm the grid contains the features used by the density bound.
    let probe = &term.grid()[Line(0)][Column(0)];
    assert_eq!(probe.c, '\t', "cells must take the expensive tab path");
    assert!(
        probe.underline_color().is_some(),
        "cells must carry an underline color"
    );

    let (formatted, cursor, hide) = ansi::formatted(&term);
    let lines: Vec<String> = ansi::contents(&term).lines().map(str::to_string).collect();
    let (kind, payload) = encode_event(&Event::Screen(ScreenView {
        lines,
        formatted,
        cursor,
        hide_cursor: hide,
        ..screen(1)
    }));
    assert_eq!(kind, KIND_SCREEN);

    let per_cell = payload.len() as f64 / f64::from(MAX_CELLS);
    // Keep the constructed density above 85 bytes per cell.
    assert!(
        per_cell >= 85.0,
        "worst-case construction degenerated: {per_cell:.1} bytes/cell"
    );
    // `Screen` payload bytes are written directly to the frame. Include a
    // 25% reserve in the size check.
    assert!(
        payload.len() + payload.len() / 4 <= MAX_FRAME as usize,
        "worst-case Screen frame no longer fits MAX_FRAME with 25 % \
             headroom: ansi::formatted emits {per_cell:.1} bytes/cell, \
             MAX_CELLS is {MAX_CELLS}, MAX_FRAME is {MAX_FRAME}; shrink \
             MAX_CELLS, cheapen the serializer, or raise MAX_FRAME",
    );
}

/// Poll `reap` until `pred` holds or the deadline passes. The sweep paths
/// are all reap-driven, so tests must go through `reap()`: a `Drop`-driven
/// test would pass while the reap-side escalation was broken.
fn reap_until(
    s: &mut Supervisor,
    budget: Duration,
    mut pred: impl FnMut(&mut Supervisor) -> bool,
) -> bool {
    wait_until(budget, || {
        s.reap();
        pred(s)
    })
}

/// Poll `reap` until the supervisor records task `id` as finished, or fail.
fn wait_exited(s: &mut Supervisor, id: u64) {
    assert!(
        reap_until(s, Duration::from_secs(5), |s| {
            s.tasks
                .iter()
                .all(|t| t.id != id || t.process.as_ref().unwrap().finished.is_some())
        }),
        "task {id} never exited"
    );
}

/// Use `/bin/sh` in `dir` so the straggler fixtures use consistent
/// background-job and trap semantics.
fn sh_sup(dir: &Path) -> Supervisor {
    sup_ctx(LaunchContext {
        env: sh_env(),
        cwd: dir.to_path_buf(),
    })
}

/// Run `script` as a background job and wait for the task leader to exit.
/// Return the task ID and the job PID read from `$!`. Start `script` with a
/// `trap` that ignores the signal the child must inherit to outlive its leader.
fn exited_leader_with_straggler(s: &mut Supervisor, dir: &Path, script: &str) -> (u64, Pid) {
    let (spid, ready) = (dir.join("spid"), dir.join("ready"));
    let id = spawn_ready(
        s,
        format!(
            "{script} & echo $! > {sp}; echo r > {r}",
            sp = spid.display(),
            r = ready.display()
        ),
        dir.to_path_buf(),
        &ready,
    );
    let straggler = read_pid(&spid);
    wait_exited(s, id);
    (id, straggler)
}

/// Verify that `Remove` sends TERM through the graveyard to every group member
/// the exited leader left behind. The `&` child stays in the shell's process group;
/// the old `finished.is_none()` guard leaked it.
#[test]
fn remove_sweeps_stragglers_of_an_exited_leader() {
    let dir = scratch("remove_sweep");
    let mut s = sh_sup(&dir);
    // The leader exits on its own; the straggler stays.
    let (id, straggler) = exited_leader_with_straggler(&mut s, &dir, "trap '' HUP; sleep 300");
    assert!(kill(straggler, None).is_ok(), "straggler should be alive");

    s.apply(Command::Remove { id });
    assert!(
        reap_until(&mut s, Duration::from_secs(5), |_| kill(straggler, None)
            .is_err()),
        "Remove never swept the straggler"
    );
    assert!(
        reap_until(&mut s, Duration::from_secs(5), |s| s.graveyard.is_empty()),
        "graveyard entry was never collected"
    );
}

/// Rerun must give the displaced task the same graceful exit as Remove:
/// TERM through the graveyard, not the straight SIGKILL a `Drop` delivers.
/// The old run's HUP-immune straggler dies of the TERM while the fresh run
/// (same id) is already up.
#[test]
fn rerun_sweeps_stragglers_of_the_old_run() {
    let dir = scratch("rerun_sweep");
    let mut s = sh_sup(&dir);
    let (id, old_straggler) = exited_leader_with_straggler(&mut s, &dir, "trap '' HUP; sleep 300");
    assert!(kill(old_straggler, None).is_ok());

    // The rerun overwrites the pid file with the *new* run's straggler.
    s.apply(Command::Restart { id });
    assert!(
        reap_until(&mut s, Duration::from_secs(5), |_| kill(
            old_straggler,
            None
        )
        .is_err()),
        "rerun never swept the old run's straggler"
    );
    // The fresh run exists under the same id; its own straggler dies with
    // the supervisor (Process::drop backstop).
    assert!(s.tasks.iter().any(|t| t.id == id));
}

/// The escalation must reach a TERM-ignoring straggler *after the leader
/// exited*: `overdue` may not be gated on the leader's exit. This is the
/// exact case a `finished.is_none()` gate silently no-ops.
#[test]
fn kill_escalation_reaches_term_ignoring_straggler_after_leader_exit() {
    let dir = scratch("kill_escalate_straggler");
    let mut s = sh_sup(&dir);
    s.set_kill_grace(Duration::from_millis(150));
    // The leader ignores HUP (inherited by the `&` child, so it survives
    // the leader's exit); the subshell ignores TERM, then execs sleep,
    // which inherits both. Only the KILL can end it.
    let (id, straggler) =
        exited_leader_with_straggler(&mut s, &dir, "trap '' HUP; (trap '' TERM; exec sleep 300)");

    s.apply(Command::Kill { id }); // TERM: ignored by the straggler
    assert!(
        reap_until(&mut s, Duration::from_secs(5), |_| kill(straggler, None)
            .is_err()),
        "reap-driven escalation never KILLed the straggler"
    );
}

/// Shutdown after removal preserves the removed task's TERM grace.
#[test]
fn shutdown_waits_for_graveyard_grace() {
    let dir = scratch("shutdown_graveyard");
    let mut s = sh_sup(&dir);
    s.set_kill_grace(Duration::from_millis(400));
    // The background process ignores HUP and TERM.
    let (id, straggler) = exited_leader_with_straggler(&mut s, &dir, "trap '' HUP TERM; sleep 300");

    s.apply(Command::Remove { id }); // graveyard: TERM sent, grace running
    // Check that the background process remains alive during the grace.
    let alive_mid_grace = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        kill(straggler, None).is_ok()
    });
    s.apply(Command::Shutdown);
    let alive_mid_grace = alive_mid_grace.join();
    let dead = wait_until(Duration::from_secs(5), || kill(straggler, None).is_err());
    // A failed escalation must not leak the fixture after shutdown clears ownership.
    if !dead {
        let _ = kill(straggler, Signal::SIGKILL);
    }
    assert!(
        alive_mid_grace.unwrap(),
        "straggler was KILLed before its grace elapsed"
    );
    assert!(dead, "straggler survived shutdown");
}

/// Leader exit must neither skip the descendant's grace nor release the
/// process-group ID before escalation.
#[test]
fn shutdown_holds_the_grace_for_members_of_an_exited_leader() {
    let dir = scratch("shutdown_leaderless");
    let mut s = sh_sup(&dir);
    s.set_kill_grace(Duration::from_millis(400));
    let (_, straggler) = exited_leader_with_straggler(&mut s, &dir, "trap '' HUP TERM; sleep 300");
    assert!(kill(straggler, None).is_ok(), "straggler should be alive");

    let alive_mid_grace = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        kill(straggler, None).is_ok()
    });
    let t0 = Instant::now();
    s.apply(Command::Shutdown);
    let elapsed = t0.elapsed();
    let alive_mid_grace = alive_mid_grace.join();
    let dead = wait_until(Duration::from_secs(5), || kill(straggler, None).is_err());
    // A failed escalation must not leak the fixture after shutdown clears ownership.
    if !dead {
        let _ = kill(straggler, Signal::SIGKILL);
    }
    assert!(
        elapsed >= Duration::from_millis(400),
        "shutdown returned in {elapsed:?} with a non-empty group: the grace was skipped"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "shutdown took {elapsed:?}: not bounded by the 400 ms grace"
    );
    assert!(
        alive_mid_grace.unwrap(),
        "straggler was KILLed before its grace elapsed"
    );
    assert!(dead, "straggler survived shutdown after its leader exited");
}

/// Completed rows retain group ownership and receive the same shutdown grace.
#[test]
fn shutdown_waits_the_grace_when_every_task_has_finished() {
    let mut s = sup(24, 80);
    s.set_kill_grace(Duration::from_millis(200));
    for _ in 0..2 {
        spawn(&mut s, "true", here());
    }
    assert!(reap_until(&mut s, Duration::from_secs(5), |s| {
        s.tasks.len() == 2
            && s.tasks
                .iter()
                .all(|t| t.process.as_ref().unwrap().finished.is_some())
    }));
    let t0 = Instant::now();
    s.apply(Command::Shutdown);
    assert!(
        t0.elapsed() >= Duration::from_millis(200),
        "shutdown of completed tasks skipped the grace: {:?}",
        t0.elapsed()
    );
}

#[test]
fn shutdown_is_prompt_when_the_fleet_is_empty() {
    let mut s = sup(24, 80);
    let t0 = Instant::now();
    s.apply(Command::Shutdown);
    assert!(t0.elapsed() < Duration::from_millis(500));
}

/// Resolve session paths from `FLEETCOM_CONFIG_DIR` in the connection's hello
/// environment for save, list, and load. Include only the override in that environment
/// to verify independence from this process's config locations.
#[test]
fn session_commands_use_the_launch_context_config_dir() {
    let dir = scratch("sess_root");
    let config = dir.join("config");
    let mut s = sup_ctx(config_ctx(&config, dir.to_path_buf(), &[]));

    s.apply(Command::SaveSession { name: "ctx".into() });
    assert!(
        config.join("sessions").join("ctx.json").is_file(),
        "save must land under the launch context's config dir"
    );
    assert!(
        s.drain()
            .iter()
            .any(|e| matches!(e, Event::Status(m) if m.starts_with("saved 'ctx'"))),
    );

    s.apply(Command::ListSessions);
    let evs = s.drain();
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::Sessions { names, .. } if names == &["ctx".to_string()])),
        "list must see the recipe save just wrote; got {evs:?}"
    );

    s.apply(Command::LoadSession { name: "ctx".into() });
    let evs = s.drain();
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::Status(m) if m.starts_with("loaded 'ctx'"))),
        "load must find the recipe under the same root; got {evs:?}"
    );
}

/// Saving and loading preserve independent group and display-name fields.
#[test]
fn load_session_restores_saved_groups_and_names() {
    let dir = scratch("sess_labels");
    let config = dir.join("config");
    let ctx = config_ctx(&config, dir.to_path_buf(), &[]);
    let mut s = sup_ctx(ctx.clone());
    spawn(&mut s, "sleep 31", dir.to_path_buf());
    let id = first_id(&mut s);
    s.apply(Command::SetName {
        id,
        name: Some("web".into()),
    });
    spawn_grouped(&mut s, "sleep 30", dir.to_path_buf(), "api");
    s.apply(Command::SaveSession {
        name: "fleet".into(),
    });
    assert!(
        s.drain()
            .iter()
            .any(|e| matches!(e, Event::Status(m) if m.starts_with("saved 'fleet': 2 command(s)"))),
        "save must still count commands"
    );

    let mut fresh = sup_ctx(ctx);
    fresh.apply(Command::LoadSession {
        name: "fleet".into(),
    });
    let tasks = snapshot(&mut fresh);
    let by_cmd = |cmd: &str| {
        let t = tasks
            .iter()
            .find(|t| t.command == cmd)
            .unwrap_or_else(|| panic!("task '{cmd}' missing after load"));
        (t.group.clone(), t.name.clone())
    };
    assert_eq!(
        by_cmd("sleep 30"),
        (Some("api".into()), None),
        "the {{cmd,group}} member must restore its group and stay unnamed"
    );
    assert_eq!(
        by_cmd("sleep 31"),
        (None, Some("web".into())),
        "the {{cmd,name}} member must restore its name and stay ungrouped"
    );
}

/// Loaded recipe groups and names are normalized before assignment.
#[test]
fn load_session_renormalizes_hand_edited_groups() {
    let dir = scratch("sess_norm");
    let config = dir.join("config");
    std::fs::create_dir_all(config.join("sessions")).unwrap();
    std::fs::write(
        config.join("sessions").join("edited.json"),
        format!(
            r#"{{"{}": [{{"cmd": "sleep 30", "group": "  x  ", "name": "  y  "}}]}}"#,
            dir.display()
        ),
    )
    .unwrap();
    let mut s = sup_ctx(config_ctx(&config, dir.to_path_buf(), &[]));
    s.apply(Command::LoadSession {
        name: "edited".into(),
    });
    let tasks = snapshot(&mut s);
    assert!(
        tasks
            .iter()
            .any(|t| t.group.as_deref() == Some("x") && t.name.as_deref() == Some("y")),
        "loaded group and name must come back normalized; got {tasks:?}"
    );
}

/// Broken JSON reports a load error rather than a missing session.
#[test]
fn load_surfaces_parse_errors_instead_of_absence() {
    let dir = scratch("sess_parse_err");
    let config = dir.join("config");
    std::fs::create_dir_all(config.join("sessions")).unwrap();
    std::fs::write(config.join("sessions").join("broken.json"), "{not json").unwrap();
    let mut s = sup_ctx(config_ctx(&config, dir.to_path_buf(), &[]));
    s.apply(Command::LoadSession {
        name: "broken".into(),
    });
    let evs = s.drain();
    assert!(
        evs.iter().any(
            |e| matches!(e, Event::Status(m) if m.starts_with("session 'broken' failed to load:"))
        ),
        "a parse failure must carry load_in's error; got {evs:?}"
    );
    assert!(
        !evs.iter()
            .any(|e| matches!(e, Event::Status(m) if m.contains("not found"))),
        "a parse failure must not read as absence; got {evs:?}"
    );
}

/// Both load paths validate every entry before admitting any recipe commands.
#[test]
fn malformed_session_and_recovery_loads_preserve_tasks_and_recipe_bytes() {
    let dir = scratch("sess_schema_err");
    let config = dir.join("config");
    let sessions = config.join("sessions");
    let recovery = sessions.join("recovery");
    std::fs::create_dir_all(&recovery).unwrap();
    let text = r#"{"dirs": {".": ["sleep 32", {"cmd": "sleep 33", "name": false}]}}"#;
    let mut s = sup_ctx(config_ctx(&config, dir.to_path_buf(), &[]));
    spawn(&mut s, "sleep 31", dir.to_path_buf());
    let existing_id = first_id(&mut s);
    s.drain();

    for (file, command, subject) in [
        (
            sessions.join("broken.json"),
            Command::LoadSession {
                name: "broken".into(),
            },
            "session 'broken'",
        ),
        (
            recovery.join("20260714-093015-11.json"),
            Command::LoadRecovery {
                stem: "20260714-093015-11".into(),
            },
            "recovery snapshot '20260714-093015-11'",
        ),
    ] {
        std::fs::write(&file, text).unwrap();
        s.apply(command);
        assert_eq!(s.tasks.len(), 1, "{subject} must add no tasks");
        assert_eq!(s.tasks[0].id, existing_id);
        assert_eq!(s.tasks[0].command, "sleep 31");
        let expected = format!(
            "{subject} failed to load: directory \".\", entry 2, field \"name\": expected a string or null"
        );
        let events = s.drain();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Status(message) if message == &expected)),
            "{events:?}"
        );
        assert_eq!(std::fs::read(&file).unwrap(), text.as_bytes());
    }
}

/// Missing recipes report "not found".
#[test]
fn load_missing_session_reads_as_not_found() {
    let dir = scratch("sess_missing");
    let config = dir.join("config");
    let mut s = sup_ctx(config_ctx(&config, dir.to_path_buf(), &[]));
    s.apply(Command::LoadSession {
        name: "ghost".into(),
    });
    assert!(
        s.drain()
            .iter()
            .any(|e| matches!(e, Event::Status(m) if m == "session 'ghost' not found")),
        "a missing recipe must still read as not found"
    );
}

/// Spawn failures have their own status bucket. An invalid `SHELL` makes both
/// recipe entries fail to spawn.
#[test]
fn load_reports_admit_failures_not_clean_success() {
    let dir = scratch("sess_admit_fail");
    let config = dir.join("config");
    std::fs::create_dir_all(config.join("sessions")).unwrap();
    std::fs::write(
        config.join("sessions").join("fleet.json"),
        format!(r#"{{"{}": ["true", "true"]}}"#, dir.display()),
    )
    .unwrap();
    let mut s = sup_ctx(config_ctx(
        &config,
        dir.to_path_buf(),
        &[("SHELL", "/nonexistent/no-such-shell")],
    ));
    s.apply(Command::LoadSession {
        name: "fleet".into(),
    });
    let evs = s.drain();
    assert!(
        evs.iter().any(|e| matches!(e, Event::Status(m)
                if m.contains("2 failed to spawn") && !m.contains("task(s)"))),
        "failed spawns must be reported, never folded into success; got {evs:?}"
    );
    assert!(
        snapshot(&mut s).is_empty(),
        "no task may exist when every spawn failed"
    );
}

/// A direct spawn queues `Spawned` before `tick` queues the matching `Tasks`
/// snapshot.
#[test]
fn spawn_acks_with_spawned_before_the_snapshot() {
    let mut s = sup(24, 80);
    spawn(&mut s, "sleep 30", here());
    s.tick();
    let evs = s.drain();
    let ack = evs
        .iter()
        .position(|e| matches!(e, Event::Spawned { .. }))
        .expect("spawn must ack with Spawned");
    let snap = evs
        .iter()
        .position(|e| matches!(e, Event::Tasks(_)))
        .expect("tick must emit a Tasks snapshot");
    assert!(ack < snap, "Spawned must precede the snapshot; got {evs:?}");
    let (Some(Event::Spawned { id }), Some(Event::Tasks(v))) = (evs.get(ack), evs.get(snap)) else {
        unreachable!();
    };
    assert_eq!(v.len(), 1);
    assert_eq!(*id, v[0].id, "the ack must name the admitted task");
}

/// Session loads admit tasks without emitting `Spawned` events.
#[test]
fn session_load_emits_no_spawned() {
    let dir = scratch("sess_no_ack");
    let config = dir.join("config");
    std::fs::create_dir_all(config.join("sessions")).unwrap();
    std::fs::write(
        config.join("sessions").join("fleet.json"),
        format!(r#"{{"{}": ["true", "true"]}}"#, dir.display()),
    )
    .unwrap();
    let mut s = sup_ctx(config_ctx(&config, dir.to_path_buf(), &[]));
    s.apply(Command::LoadSession {
        name: "fleet".into(),
    });
    s.tick();
    let evs = s.drain();
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::Tasks(v) if v.len() == 2)),
        "both entries must be admitted; got {evs:?}"
    );
    assert!(
        !evs.iter().any(|e| matches!(e, Event::Spawned { .. })),
        "a session load must not ack; got {evs:?}"
    );
}

/// Verify that direct spawns refuse commands over `MAX_COMMAND_LEN` with a
/// notice, no `Spawned` acknowledgment, and no task.
#[test]
fn spawn_refuses_over_length_command() {
    let mut s = sup(24, 80);
    spawn(&mut s, "x".repeat(MAX_COMMAND_LEN + 1), here());
    let evs = s.drain();
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::Status(m) if m.contains("command too long"))),
        "an over-length spawn must be refused with a notice"
    );
    assert!(
        !evs.iter().any(|e| matches!(e, Event::Spawned { .. })),
        "a refused spawn must not ack; got {evs:?}"
    );
    assert!(
        snapshot(&mut s).is_empty(),
        "no task may exist after a refused spawn"
    );
}

/// Session loads skip over-length commands and admit valid entries.
#[test]
fn load_skips_over_length_commands() {
    let dir = scratch("sess_cmd_len");
    let config = dir.join("config");
    std::fs::create_dir_all(config.join("sessions")).unwrap();
    std::fs::write(
        config.join("sessions").join("big.json"),
        format!(
            r#"{{"{}": ["true", "{}"]}}"#,
            dir.display(),
            "x".repeat(MAX_COMMAND_LEN + 1)
        ),
    )
    .unwrap();
    let mut s = sup_ctx(config_ctx(&config, dir.to_path_buf(), &[]));
    s.apply(Command::LoadSession { name: "big".into() });
    let evs = s.drain();
    assert!(
        evs.iter().any(|e| matches!(e, Event::Status(m)
                if m.contains("1 task(s)") && m.contains("1 skipped"))),
        "the over-length entry must be counted as skipped; got {evs:?}"
    );
}

/// Treat an empty `FLEETCOM_CONFIG_DIR` as unset. Stop at `launch_env_path`
/// to avoid using the user's session directory. We check for an empty
/// `FLEETCOM_RUNTIME_DIR` separately before connecting.
#[test]
fn an_empty_config_dir_in_the_launch_context_counts_as_unset() {
    let resolve = |value: &str| {
        sup_ctx(LaunchContext {
            env: vec![(session::FLEETCOM_CONFIG_DIR.into(), value.into())],
            cwd: here(),
        })
        .launch_env_path(session::FLEETCOM_CONFIG_DIR)
    };
    assert_eq!(resolve(""), None);
    for kept in ["/abs", "rel", " "] {
        assert_eq!(resolve(kept), Some(PathBuf::from(kept)));
    }
}

/// Spawns inherit only the installed launch-context environment.
#[test]
fn spawn_uses_the_launch_context_env_not_the_process_env() {
    assert!(
        std::env::var_os("USER").is_some(),
        "test needs USER set in the process env to prove it doesn't leak"
    );
    let dir = scratch("hello_env");
    let out = dir.join("out");
    let mut s = sup_ctx(LaunchContext {
        env: vec![("FLEETCOM_MARKER".into(), "xyzzy".into())],
        cwd: dir.to_path_buf(),
    });
    spawn(
        &mut s,
        format!(
            "printf '%s:%s' \"$FLEETCOM_MARKER\" \"${{USER:-unset}}\" > {}",
            out.display()
        ),
        dir.to_path_buf(),
    );
    let ok = reap_until(&mut s, Duration::from_secs(5), |_| {
        std::fs::read_to_string(&out).is_ok_and(|c| !c.is_empty())
    });
    assert!(ok, "the marker task never wrote its output");
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "xyzzy:unset");
}

/// A supervisor with no launch context refuses every launch path (spawn,
/// rerun, session load) with a status notice.
#[test]
fn launch_without_context_is_refused() {
    let mut s = Supervisor::new(24, 80, 2000);
    spawn(&mut s, "true", here());
    assert!(
        s.drain()
            .iter()
            .any(|e| matches!(e, Event::Status(m) if m.contains("no launch context"))),
        "context-less spawn must be refused with a status notice"
    );
    assert!(
        snapshot(&mut s).is_empty(),
        "no task may exist after a refused spawn"
    );

    s.apply(Command::LoadSession { name: "any".into() });
    let evs = s.drain();
    assert!(
        evs.iter().any(|e| matches!(e, Event::Status(m)
                if m.contains("no launch context") || m.contains("not found"))),
        "context-less load must not spawn; got {evs:?}"
    );
}

/// A `Command::Key` is encoded against the child's live cursor-key mode.
#[test]
fn key_command_encodes_against_live_cursor_mode() {
    let dir = scratch("key_live_mode");
    let (ready, out) = (dir.join("ready"), dir.join("out"));
    let mut s = sh_sup(&dir);

    // Raw mode lets `cat` receive ESC-prefixed keys without a newline. The
    // child enables DECCKM before alternate-screen mode, so observing the
    // alternate screen also confirms that DECCKM has been processed.
    let id = spawn_ready(
        &mut s,
        format!(
            "stty raw 2>/dev/null; printf '\\033[?1h\\033[?1049h'; echo r > {r}; cat > {o}",
            r = ready.display(),
            o = out.display()
        ),
        dir.to_path_buf(),
        &ready,
    );

    let app_cursor_on = |s: &Supervisor| {
        s.tasks
            .iter()
            .find(|t| t.id == id)
            .is_some_and(|t| t.process.as_ref().unwrap().input_hints().1)
    };
    assert!(
        wait_until(Duration::from_secs(5), || app_cursor_on(&s)),
        "child never entered application-cursor mode"
    );

    // An unmodified Up uses SS3 while application-cursor mode is active.
    s.apply(Command::Key {
        id,
        code: Key::Up,
        mods: Mods::default(),
    });
    let up: &[u8] = b"\x1bOA";
    assert!(
        wait_until(Duration::from_secs(5), || {
            std::fs::read(&out).is_ok_and(|b| b == up)
        }),
        "Up under app-cursor must arrive as SS3 ESC O A; got {:?}",
        std::fs::read(&out)
    );

    // A modified cursor key uses CSI even in application-cursor mode.
    s.apply(Command::Key {
        id,
        code: Key::Left,
        mods: Mods {
            alt: true,
            ..Mods::default()
        },
    });
    let total: &[u8] = b"\x1bOA\x1b[1;3D";
    assert!(
        wait_until(Duration::from_secs(5), || {
            std::fs::read(&out).is_ok_and(|b| b == total)
        }),
        "Alt+Left must force CSI 1;3D under app-cursor; got {:?}",
        std::fs::read(&out)
    );

    s.apply(Command::Kill { id });
}

// --- recovery-snapshot writer -------------------------------------------

/// Build a supervisor with recovery enabled at test-specific intervals.
fn recovery_sup(config: &Path, cwd: PathBuf, debounce: Duration, cadence: Duration) -> Supervisor {
    let mut s = sup_ctx(config_ctx(config, cwd, &[]));
    s.set_recovery_timing(debounce, cadence);
    s
}

/// Sorted recovery-snapshot filenames under `config`'s session root.
fn recovery_files(config: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(config.join("sessions").join("recovery"))
        .map(|it| {
            it.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Read the sole recovery snapshot under `config`'s session root as text.
fn recovery_text(config: &Path) -> String {
    let files = recovery_files(config);
    assert_eq!(
        files.len(),
        1,
        "one incarnation owns one snapshot: {files:?}"
    );
    std::fs::read_to_string(config.join("sessions").join("recovery").join(&files[0])).unwrap()
}

/// Check for a pending debounced recipe pass, then clear its timestamp.
fn take_dirty(s: &mut Supervisor) -> bool {
    s.recovery.last_mutation.take().is_some()
}

/// Schedule recovery for recipe-changing commands, including marks and rejected
/// commands. Exclude `Kill`: lifecycle is not part of the recipe.
#[test]
fn recovery_arms_on_recipe_mutations_not_kill() {
    let mut s = sup(24, 80);
    assert!(!take_dirty(&mut s), "a fresh supervisor starts clean");

    spawn(&mut s, "sleep 30", here());
    assert!(take_dirty(&mut s), "Spawn must arm");
    let id = first_id(&mut s);

    s.recovery.last_mutation = None; // Reset after the tick in first_id.
    s.apply(Command::Tag { id, on: true });
    assert!(take_dirty(&mut s), "Tag must arm");

    s.apply(Command::Flagship { id: Some(id) });
    assert!(take_dirty(&mut s), "Flagship must arm");

    s.apply(Command::Kill { id });
    assert!(
        !take_dirty(&mut s),
        "Kill is lifecycle, not recipe state, and must not arm"
    );

    s.apply(Command::SetGroup {
        id,
        group: Some("api".into()),
    });
    assert!(take_dirty(&mut s), "SetGroup must arm");

    s.apply(Command::SetName {
        id,
        name: Some("server".into()),
    });
    assert!(take_dirty(&mut s), "SetName must arm");

    s.apply(Command::Restart { id });
    assert!(take_dirty(&mut s), "Restart must arm");

    s.apply(Command::LoadSession {
        name: "ghost".into(),
    });
    assert!(take_dirty(&mut s), "LoadSession must arm");

    s.apply(Command::LoadRecovery {
        stem: "20990101-000000-1".into(),
    });
    assert!(take_dirty(&mut s), "LoadRecovery must arm");

    s.apply(Command::SpawnAgent {
        agent: "vim".into(),
        cwd: here(),
        group: None,
    });
    assert!(take_dirty(&mut s), "SpawnAgent must arm, even when refused");

    s.apply(Command::Remove { id });
    assert!(take_dirty(&mut s), "Remove must arm");
}

/// Drain and return the newest `Agents` list, without ticking.
fn agents_of(s: &mut Supervisor) -> Vec<String> {
    s.drain()
        .into_iter()
        .rev()
        .find_map(|e| match e {
            Event::Agents(a) => Some(a),
            _ => None,
        })
        .expect("expected an Agents event")
}

/// Spell `dir` relative to this process's cwd through `..` components. Although reachable
/// from here, this path must be excluded from discovery: at exec, it would be resolved
/// against the task's cwd.
fn relative_spelling(dir: &Path) -> PathBuf {
    use std::path::Component;
    let ups = here()
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .count();
    std::iter::repeat_n("..", ups)
        .collect::<PathBuf>()
        .join(dir.strip_prefix("/").unwrap())
}

/// On context install, queue the registered agents found on its `PATH` in registry order.
/// Ignore unregistered executables and relative components. Send the whole list on every
/// install, including an empty list without `PATH`, to clear stale menu entries on
/// reconnect.
#[test]
fn launch_context_install_discovers_agents_in_registry_order() {
    let dir = scratch("discover");
    let (a, b, c) = (dir.join("a"), dir.join("b"), dir.join("c"));
    for d in [&a, &b, &c] {
        std::fs::create_dir_all(d).unwrap();
    }
    write_executable(&a.join("claude"), "");
    write_executable(&a.join("vim"), "");
    write_executable(&b.join("omp"), "");
    write_executable(&b.join("codex"), "");
    write_executable(&c.join("grok"), "");
    let rel = relative_spelling(&c);
    assert!(
        std::fs::metadata(rel.join("grok")).is_ok(),
        "premise: the relative spelling reaches grok from here"
    );
    let ctx = |dirs: &[&Path]| LaunchContext {
        env: vec![("PATH".into(), std::env::join_paths(dirs).unwrap())],
        cwd: dir.to_path_buf(),
    };

    let mut s = Supervisor::new(24, 80, 2000);
    assert!(
        s.drain().is_empty(),
        "no discovery before a context is installed"
    );
    s.set_launch_context(ctx(&[&b, &rel, &a]));
    assert_eq!(agents_of(&mut s), ["claude", "codex", "omp"]);
    s.set_launch_context(ctx(&[&a]));
    assert_eq!(agents_of(&mut s), ["claude"]);
    s.set_launch_context(LaunchContext {
        env: Vec::new(),
        cwd: dir.to_path_buf(),
    });
    assert_eq!(agents_of(&mut s), Vec::<String>::new());
}

/// Admit a managed task for a registered word found on the context's `PATH` through
/// `Command::SpawnAgent`. Acknowledge with `Spawned` and set `managed` in the snapshot.
/// Keep literal spawns of the same word unmanaged.
#[test]
fn spawn_agent_admits_a_managed_task() {
    let dir = scratch("spawn_agent");
    let bin = dir.join("bin");
    install_fake_notifier(&bin.join("claude"), &dir.join("argv"));
    // Keep capture assets and the registry read inside the scratch tree.
    let mut s = sup_ctx(LaunchContext {
        env: vec![
            ("PATH".into(), bin.as_os_str().to_os_string()),
            (
                FLEETCOM_RUNTIME_DIR.into(),
                dir.join("run").into_os_string(),
            ),
            (
                "CLAUDE_CONFIG_DIR".into(),
                dir.join("claude-home").into_os_string(),
            ),
        ],
        cwd: dir.to_path_buf(),
    });
    assert_eq!(agents_of(&mut s), ["claude"]);

    s.apply(Command::SpawnAgent {
        agent: "claude".into(),
        cwd: dir.to_path_buf(),
        group: Some("agents".into()),
    });
    let id = spawned_id(&mut s);
    let v = view_of(&mut s, id);
    assert!(v.managed, "a SpawnAgent task must report managed");
    assert_eq!(v.command, "claude", "the row shows the program word");
    assert_eq!(v.group.as_deref(), Some("agents"));

    spawn(&mut s, "claude", dir.to_path_buf());
    let literal = spawned_id(&mut s);
    assert!(
        !view_of(&mut s, literal).managed,
        "a typed word is a literal task"
    );
}

/// Build a launch context with only `bin` on `PATH`. Keep capture assets and the
/// Claude registry in `dir`.
fn agent_path_ctx(dir: &Path, bin: &Path) -> LaunchContext {
    LaunchContext {
        env: vec![
            ("PATH".into(), bin.as_os_str().to_os_string()),
            (
                FLEETCOM_RUNTIME_DIR.into(),
                dir.join("run").into_os_string(),
            ),
            (
                "CLAUDE_CONFIG_DIR".into(),
                dir.join("claude-home").into_os_string(),
            ),
        ],
        cwd: dir.to_path_buf(),
    }
}

/// Install a fake `claude` in `bin` that runs until signalled. Write it beside the
/// target and rename it over the target to use a new inode on each call.
fn install_resident_claude(bin: &Path) {
    std::fs::create_dir_all(bin).unwrap();
    let staged = bin.join(".claude.staged");
    write_executable(&staged, "exec /bin/sleep 30");
    std::fs::rename(&staged, bin.join("claude")).unwrap();
}

/// Launch a managed `claude` in `cwd` and return its id.
fn spawn_claude(s: &mut Supervisor, cwd: &Path) -> u64 {
    s.apply(Command::SpawnAgent {
        agent: "claude".into(),
        cwd: cwd.to_path_buf(),
        group: None,
    });
    spawned_id(s)
}

/// Tick once and return each task's `upgrade` text, keyed by id.
fn upgrades(s: &mut Supervisor) -> BTreeMap<u64, Option<String>> {
    snapshot(s).into_iter().map(|t| (t.id, t.upgrade)).collect()
}

/// Report `upgrade available` for a live managed agent after replacing its binary.
/// Clear the notice once we can no longer find the binary. Restrict the notice to
/// live managed agents, even when a literal task runs the same file. Resolve the
/// binary anew when starting a stopped or finished managed task with `r`.
#[test]
fn upgrade_marks_only_live_managed_runs_whose_binary_changed() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("upgrade_detect");
    let bin = dir.join("bin");
    install_resident_claude(&bin);
    let mut s = sup_ctx(agent_path_ctx(&dir, &bin));
    s.set_binary_refresh(Duration::ZERO);

    let live = spawn_claude(&mut s, &dir);
    let done = spawn_claude(&mut s, &dir);
    spawn(&mut s, "claude", dir.to_path_buf());
    let typed = spawned_id(&mut s);
    let stopped = s.next_id;
    let parked = Task::stopped(
        stopped,
        "claude".into(),
        dir.to_path_buf(),
        harness::registered("claude"),
        None,
    );
    s.enroll(parked, None, None);
    s.apply(Command::Kill { id: done });
    wait_for_lifecycle(&mut s, done, Lifecycle::finished);

    let none = |ids: &[u64]| -> BTreeMap<u64, Option<String>> {
        ids.iter().map(|&id| (id, None)).collect()
    };
    let all = [live, done, typed, stopped];
    assert_eq!(upgrades(&mut s), none(&all), "nothing changed on disk yet");

    install_resident_claude(&bin);
    let mut want = none(&all);
    want.insert(live, Some(UPGRADE_AVAILABLE.into()));
    assert_eq!(upgrades(&mut s), want, "only the live managed run is stale");

    // Clear the execute bits to exclude the binary from lookup. On macOS,
    // we risk losing the new process to SIGKILL if we unlink the binary.
    // See `upgrade_rechecks_the_binary_before_terminating`.
    std::fs::set_permissions(bin.join("claude"), std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        upgrades(&mut s),
        none(&all),
        "with no executable on PATH, nothing is known to be newer"
    );
}

/// Cache the newest launch's binary identity. If we launch after an upgrade but
/// before the next refresh, mark the earlier run stale immediately and consider the
/// new run current. Resolve again for a new launch context before the next snapshot.
#[test]
fn upgrade_cache_follows_launches_and_context_changes() {
    let dir = scratch("upgrade_cache");
    let (bin, other) = (dir.join("bin"), dir.join("other"));
    install_resident_claude(&bin);
    install_resident_claude(&other);
    // Use the production interval so we can check the cache before a refresh.
    let mut s = sup_ctx(agent_path_ctx(&dir, &bin));

    let old = spawn_claude(&mut s, &dir);
    assert_eq!(view_of(&mut s, old).upgrade, None);
    install_resident_claude(&bin);
    let new = spawn_claude(&mut s, &dir);
    let got = upgrades(&mut s);
    assert_eq!(got[&old].as_deref(), Some(UPGRADE_AVAILABLE));
    assert_eq!(got[&new], None, "a launch after the upgrade is current");

    // Change the launch context so we would use `other/claude` to rerun either task.
    s.set_launch_context(agent_path_ctx(&dir, &other));
    let got = upgrades(&mut s);
    assert_eq!(got[&old].as_deref(), Some(UPGRADE_AVAILABLE));
    assert_eq!(got[&new].as_deref(), Some(UPGRADE_AVAILABLE));
}

// --- `Upgrade` ----------------------------------------------------------

/// Session ID a stub agent registers in the claude registry under its own PID.
const STUB_REGISTRY_ID: &str = "11111111-2222-4333-8444-555555555555";

/// Install a stub agent `name` in `bin` and control it through files in `dir`.
/// On launch the stub appends its argv to `dir/argv` and registers `STUB_REGISTRY_ID`
/// in the Claude registry in `dir` (see `agent_path_ctx`). On SIGTERM the stub deletes
/// its registry entry as Claude does, waits for removal of `dir/hold`, and exits 143.
/// At startup it reads `dir/mode` once and, if we supplied `dir/opened`, writes it
/// to the capture file as if the user had entered `/resume`. For Claude, the stub
/// stamps the capture with its PID. After setting up signal handling, the stub
/// touches `dir/ready.<pid>` and acts according to the mode.
///
/// - In `working` or `blocked`, report that OSC 7501 state and wait.
/// - In `turn`, report `working`, then report `idle` after one line of input and wait.
/// - In `deaf`, ignore SIGTERM and wait.
/// - In `titles`, set the window title from each input line without reporting OSC 7501.
/// - In `alt-titles`, enter the alternate screen and process input as in `titles`.
/// - In any other mode, wait.
///
/// Write the stub beside the target and rename it over the target to use a new inode
/// on each call.
fn install_agent_stub(dir: &Path, bin: &Path, name: &str) {
    std::fs::create_dir_all(bin).unwrap();
    let staged = bin.join(format!(".{name}.staged"));
    write_executable(
        &staged,
        &format!(
            r#"d='{d}'
echo "$*" >> "$d/argv"
/bin/mkdir -p "$d/claude-home/sessions"
rec="$d/claude-home/sessions/$$.json"
printf '{{"pid":%s,"sessionId":"{STUB_REGISTRY_ID}","cwd":"%s","startedAt":%s,"kind":"interactive"}}' $$ "$d" "$(($(/bin/date +%s) * 1000))" > "$rec"
mode=$(/bin/cat "$d/mode" 2>/dev/null)
trap '/bin/rm -f "$rec"; while [ -e "$d/hold" ]; do /bin/sleep 0.01; done; exit 143' TERM
[ "$mode" = deaf ] && trap '' TERM
if [ -e "$d/opened" ]; then
  {{ case '{name}' in claude|agy) printf '%s\n' $$ ;; esac; /bin/cat "$d/opened"; }} > "$FLEETCOM_CAPTURE_FILE"
fi
: > "$d/ready.$$"
case "$mode" in
  working) printf '\033]7501;state=working\007' ;;
  blocked) printf '\033]7501;state=blocked:kind=permission\007' ;;
  turn) printf '\033]7501;state=working\007'; read -r _; printf '\033]7501;state=idle\007' ;;
  alt-titles) printf '\033[?1049h' ;;
esac
case "$mode" in
  *titles) while read -r t; do printf '\033]0;%s\007' "$t"; done ;;
esac
/bin/sleep 30 &
wait"#,
            d = dir.display()
        ),
    );
    std::fs::rename(&staged, bin.join(name)).unwrap();
}

/// Set the mode for the next stub in `dir`. Use `None` to have the stub wait.
fn stub_mode(dir: &Path, mode: Option<&str>) {
    match mode {
        Some(m) => std::fs::write(dir.join("mode"), m).unwrap(),
        None => {
            let _ = std::fs::remove_file(dir.join("mode"));
        }
    }
}

/// Wait for `launches` stub processes to record their argv and return one line per launch.
fn stub_argv(dir: &Path, launches: usize) -> Vec<String> {
    let read = || -> Vec<String> {
        std::fs::read_to_string(dir.join("argv"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    };
    wait_until(Duration::from_secs(5), || read().len() >= launches);
    read()
}

/// Launch managed `agent` in `dir` under a stub-driven supervisor and return it with the
/// task id. Re-resolve binaries on every tick so we detect replacements immediately.
fn stub_fleet(dir: &Path, agent: &str, mode: Option<&str>) -> (Supervisor, u64) {
    let bin = dir.join("bin");
    install_agent_stub(dir, &bin, agent);
    stub_mode(dir, mode);
    let mut s = sup_ctx(agent_path_ctx(dir, &bin));
    s.set_binary_refresh(Duration::ZERO);
    s.apply(Command::SpawnAgent {
        agent: agent.into(),
        cwd: dir.to_path_buf(),
        group: None,
    });
    let id = spawned_id(&mut s);
    wait_stub_ready(&s, dir, id);
    (s, id)
}

/// Wait for the current stub for task `id` to register and install its signal handler.
fn wait_stub_ready(s: &Supervisor, dir: &Path, id: u64) {
    let t = s.tasks.iter().find(|t| t.id == id).unwrap();
    let pid = t.process.as_ref().unwrap().pid().unwrap();
    let ready = dir.join(format!("ready.{pid}"));
    assert!(
        wait_until(Duration::from_secs(5), || ready.exists()),
        "stub {pid} never became ready"
    );
}

/// Tick until we resolve a preview for task `id` that matches `pred`, or fail with `why`.
fn tick_until_preview_of(s: &mut Supervisor, id: u64, why: &str, pred: impl Fn(&Preview) -> bool) {
    let ok = wait_until(Duration::from_secs(5), || pred(&view_of(s, id).preview));
    assert!(ok, "{why}");
}

/// Replace `agent`'s binary and tick until we mark task `id` upgradable.
fn make_stale(s: &mut Supervisor, dir: &Path, agent: &str, id: u64) {
    install_agent_stub(dir, &dir.join("bin"), agent);
    assert_eq!(
        view_of(s, id).upgrade.as_deref(),
        Some(UPGRADE_AVAILABLE),
        "the swap must mark the run stale"
    );
}

/// Apply `Upgrade` for `id` and return the resulting statuses.
fn upgrade_statuses(s: &mut Supervisor, id: u64) -> Vec<String> {
    s.apply(Command::Upgrade { id });
    s.drain()
        .into_iter()
        .filter_map(|e| match e {
            Event::Status(m) => Some(m),
            _ => None,
        })
        .collect()
}

/// Tick until we see `run` for task `id`. Fail if we see the row marked finished
/// along the way. Return the statuses queued meanwhile.
fn tick_until_run(s: &mut Supervisor, id: u64, run: u32) -> Vec<String> {
    let mut statuses = Vec::new();
    let ok = wait_until(Duration::from_secs(5), || {
        s.tick();
        for e in s.drain() {
            match e {
                Event::Tasks(v) => {
                    let t = v.iter().find(|t| t.id == id).expect("the row stays");
                    assert!(
                        !t.lifecycle.finished(),
                        "a snapshot showed the terminated run: {:?}",
                        t.lifecycle
                    );
                }
                Event::Status(m) => statuses.push(m),
                _ => {}
            }
        }
        s.tasks.iter().any(|t| t.id == id && t.run == run)
    });
    assert!(ok, "task {id} never relaunched as run {run}");
    statuses
}

/// Refuse `Upgrade`, changing nothing, for a literal task, a finished run, a run that is
/// not stale, an unknown id, and an agent that is working, blocked, or has had a turn with
/// no known session ID.
#[test]
fn upgrade_refuses_runs_that_are_not_stale_or_not_at_rest() {
    let live = |s: &Supervisor, id: u64| {
        s.tasks
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.process.as_ref())
            .filter(|p| p.finished.is_none() && !p.terminating())
            .map(|p| p.pid())
    };
    let refused = |s: &mut Supervisor, case: &str, id: u64, want: &str| {
        let before = live(s, id);
        assert_eq!(upgrade_statuses(s, id), vec![want.to_string()], "{case}");
        assert!(
            s.upgrades.is_empty(),
            "{case}: a refusal must queue nothing"
        );
        assert_eq!(
            live(s, id),
            before,
            "{case}: a refusal must leave a live run running"
        );
    };

    // Not stale, then finished, then literal, then unknown.
    let dir = scratch("upgrade_refuse_rest");
    let (mut s, id) = stub_fleet(&dir, "claude", None);
    refused(&mut s, "not stale", id, "no upgrade available");
    // Use an absolute path because we put only the stub on `PATH`. With bare `sleep`,
    // the shell would exit 127 immediately and race the exit poll during the refusal.
    spawn(&mut s, "/bin/sleep 30", dir.to_path_buf());
    let literal = spawned_id(&mut s);
    make_stale(&mut s, &dir, "claude", id);
    refused(&mut s, "literal", literal, "no upgrade available");
    refused(&mut s, "unknown id", 999, "no upgrade available");
    s.apply(Command::Kill { id });
    wait_for_lifecycle(&mut s, id, Lifecycle::finished);
    refused(&mut s, "finished", id, "no upgrade available");

    let dir = scratch("upgrade_refuse_working");
    let (mut s, id) = stub_fleet(&dir, "claude", Some("working"));
    tick_until_preview_of(&mut s, id, "never reported working", |p| p.working);
    make_stale(&mut s, &dir, "claude", id);
    refused(
        &mut s,
        "working",
        id,
        "claude is working · upgrade when it's idle",
    );

    let dir = scratch("upgrade_refuse_blocked");
    let (mut s, id) = stub_fleet(&dir, "claude", Some("blocked"));
    tick_until_preview_of(&mut s, id, "never reported blocked", |p| {
        p.rule == Some("osc7501:blocked")
    });
    make_stale(&mut s, &dir, "claude", id);
    refused(
        &mut s,
        "blocked",
        id,
        "claude is blocked · upgrade when it's idle",
    );

    // Omp depends on its capture extension for a session ID. The stub omits the capture,
    // so we cannot resume it after a turn.
    let dir = scratch("upgrade_refuse_no_id");
    let (mut s, id) = stub_fleet(&dir, "omp", Some("turn"));
    tick_until_preview_of(&mut s, id, "never reported working", |p| p.working);
    s.apply(Command::Key {
        id,
        code: Key::Enter,
        mods: Mods::default(),
    });
    tick_until_preview_of(&mut s, id, "never went idle", |p| !p.working);
    make_stale(&mut s, &dir, "omp", id);
    refused(
        &mut s,
        "no session ID",
        id,
        "omp has no session ID · use X then r",
    );
}

/// Upgrade a stale Claude at rest after a turn. Terminate it, then relaunch the same row
/// as the next run on the new binary, resuming the ID read from the live registry before
/// termination (the stub deletes its record on SIGTERM). Never show the SIGTERM exit,
/// keep the flagship mark, and refuse a second `U` while the first is pending, whether
/// the terminated run is still exiting or has exited.
#[test]
fn upgrade_relaunches_a_resting_agent_in_place_and_resumes_its_conversation() {
    let dir = scratch("upgrade_resume");
    let (mut s, id) = stub_fleet(&dir, "claude", Some("turn"));
    s.apply(Command::Flagship { id: Some(id) });
    s.apply(Command::Tag { id, on: true });
    tick_until_preview_of(&mut s, id, "never reported working", |p| p.working);
    s.apply(Command::Key {
        id,
        code: Key::Enter,
        mods: Mods::default(),
    });
    tick_until_preview_of(&mut s, id, "never went idle", |p| !p.working);
    stub_mode(&dir, None);
    make_stale(&mut s, &dir, "claude", id);

    // Hold the stub's exit, after its registry record is gone, through the repeat.
    let hold = dir.join("hold");
    std::fs::write(&hold, b"").unwrap();
    assert_eq!(upgrade_statuses(&mut s, id), Vec::<String>::new());
    assert!(s.tasks[0].process.as_ref().unwrap().terminating());
    assert_eq!(
        upgrade_statuses(&mut s, id),
        vec!["upgrade already in progress".to_string()],
        "a repeat while the run is still exiting"
    );
    assert!(
        s.tasks[0].process.as_ref().unwrap().finished.is_none(),
        "the held stub must still be running"
    );

    // Release the stub and latch its exit without reaping, so we still have a pending relaunch.
    std::fs::remove_file(&hold).unwrap();
    let exited = wait_until(Duration::from_secs(5), || {
        let p = s.tasks[0].process.as_mut().unwrap();
        let _ = p.poll_exit();
        p.finished.is_some()
    });
    assert!(exited, "the released stub never exited");
    assert_eq!(
        upgrade_statuses(&mut s, id),
        vec!["upgrade already in progress".to_string()],
        "a repeat after the run exited"
    );

    let statuses = tick_until_run(&mut s, id, 1);
    assert_eq!(statuses, vec!["upgraded claude".to_string()]);
    let t = view_of(&mut s, id);
    assert!(!t.lifecycle.finished(), "the relaunch must be live");
    assert_eq!(t.upgrade, None, "the relaunch runs the current binary");
    assert!(t.flagship && t.tagged, "an upgrade keeps the row's marks");
    assert_eq!(s.flagship, Some(id));
    let p = s.tasks[0].process.as_ref().unwrap();
    assert_eq!(
        p.binary,
        harness::BinaryIdentity::of(&dir.join("bin").join("claude"))
    );
    assert!(p.conversation, "a resumed run has a conversation");
    assert!(s.upgrades.is_empty());

    let argv = stub_argv(&dir, 2);
    assert_eq!(argv.len(), 2, "{argv:#?}");
    assert!(argv[0].starts_with("--session-id "), "{argv:#?}");
    assert!(
        argv[1].starts_with(&format!("--resume {STUB_REGISTRY_ID} ")),
        "{argv:#?}"
    );
}

/// Relaunch a fresh agent without a turn under a new ID, since we cannot resume
/// a pinned Claude ID without a transcript.
#[test]
fn upgrade_relaunches_a_never_prompted_agent_fresh() {
    let dir = scratch("upgrade_fresh");
    let (mut s, id) = stub_fleet(&dir, "claude", None);
    make_stale(&mut s, &dir, "claude", id);
    assert_eq!(upgrade_statuses(&mut s, id), Vec::<String>::new());
    tick_until_run(&mut s, id, 1);

    let argv = stub_argv(&dir, 2);
    assert_eq!(argv.len(), 2, "{argv:#?}");
    let pin = |line: &str| {
        line.strip_prefix("--session-id ")
            .and_then(|rest| rest.split(' ').next())
            .map(str::to_string)
    };
    let (old, new) = (pin(&argv[0]), pin(&argv[1]));
    assert!(old.is_some() && new.is_some(), "{argv:#?}");
    assert_ne!(old, new, "a fresh relaunch mints a new ID");
    assert!(!argv[1].contains("--resume"), "{argv:#?}");
}

/// After `/resume` in a fresh Claude, omp, or agy session, pass the captured ID to
/// `--resume` on upgrade even before the first turn. Keep the ID even if we can't
/// find the Claude transcript. With only a Claude startup hook, start fresh.
#[test]
fn upgrade_resumes_a_conversation_opened_without_a_turn() {
    const OPENED: &str = "01a0077c-e18e-7000-ae0b-016f4834b6e9";
    let cases = [
        ("claude", crate::testutil::hook_json(OPENED, "resume"), true),
        (
            "claude",
            crate::testutil::hook_json(OPENED, "resume").replace("/dev/null", "/nonexistent.jsonl"),
            true,
        ),
        (
            "claude",
            crate::testutil::hook_json(OPENED, "startup"),
            false,
        ),
        (
            "omp",
            format!(r#"{{"reason":"session_switch","sessionId":"{OPENED}"}}"#),
            true,
        ),
        // Prefix the ID with the task leader's PID in the stub, as for Claude.
        ("agy", OPENED.to_string(), true),
    ];
    for (n, (agent, payload, resumes)) in cases.into_iter().enumerate() {
        let dir = scratch(&format!("upgrade_opened_{n}"));
        // Omit the trailing newline for agy's v1 format. We can parse the Claude and omp
        // JSON without it too.
        std::fs::write(dir.join("opened"), payload).unwrap();
        let (mut s, id) = stub_fleet(&dir, agent, None);
        make_stale(&mut s, &dir, agent, id);
        assert_eq!(
            upgrade_statuses(&mut s, id),
            Vec::<String>::new(),
            "{agent} {n}"
        );
        tick_until_run(&mut s, id, 1);

        let argv = stub_argv(&dir, 2);
        assert_eq!(argv.len(), 2, "{agent} {n}: {argv:#?}");
        assert_eq!(
            argv[1].starts_with(&format!("--resume {OPENED} ")),
            resumes,
            "{agent} {n}: {argv:#?}"
        );
        if !resumes {
            assert!(!argv[1].contains("--resume"), "{agent} {n}: {argv:#?}");
        }
    }
}

/// Confirm staleness with a fresh lookup before terminating. If we can no longer run
/// the replacement or we find the original file again, refuse the upgrade. Keep the
/// agent alive, leave no relaunch queued, and drop the marker immediately.
#[test]
fn upgrade_rechecks_the_binary_before_terminating() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("upgrade_recheck");
    let (mut s, id) = stub_fleet(&dir, "claude", None);
    let bin = dir.join("bin").join("claude");
    let launched = dir.join("launched");
    std::fs::hard_link(&bin, &launched).unwrap();
    let pid = s.tasks[0].process.as_ref().unwrap().pid();

    let refused = |s: &mut Supervisor, case: &str| {
        assert_eq!(
            upgrade_statuses(s, id),
            vec![NO_UPGRADE.to_string()],
            "{case}"
        );
        assert!(s.upgrades.is_empty(), "{case}: nothing may be pending");
        let p = s.tasks[0].process.as_ref().unwrap();
        assert!(
            p.finished.is_none() && !p.terminating() && p.pid() == pid,
            "{case}: the run must stay live: finished={:?} terminating={} pid={:?}, launched as {pid:?}; screen: {:#?}",
            p.finished,
            p.terminating(),
            p.pid(),
            p.screen_lines(),
        );
        // Check before the next refresh to attribute the cleared marker to the recheck.
        assert_eq!(view_of(s, id).upgrade, None, "{case}: the marker must drop");
    };

    make_stale(&mut s, &dir, "claude", id);
    s.set_binary_refresh(Duration::from_secs(3600));
    // Clear the execute bit to exclude the file from lookup while keeping it on disk.
    // Under load, macOS syspolicyd can scan the stub's `/bin/sleep` after we unlink the
    // executable. If it cannot open the main executable, it treats the process as
    // malware and sends SIGKILL. This test needs the process alive.
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();
    refused(&mut s, "replacement no longer executable");

    s.set_binary_refresh(Duration::ZERO);
    make_stale(&mut s, &dir, "claude", id);
    s.set_binary_refresh(Duration::from_secs(3600));
    std::fs::rename(&launched, &bin).unwrap();
    refused(&mut s, "launched file restored");
}

/// Remove the binary before the agent exits to force a failed relaunch and verify we
/// mark the row finished. Restore the binary and rerun with `r` to verify we resume
/// the registry ID read before termination.
#[test]
fn failed_upgrade_relaunch_leaves_r_the_decided_conversation() {
    let dir = scratch("upgrade_relaunch_fails");
    let (mut s, id) = stub_fleet(&dir, "claude", Some("turn"));
    tick_until_preview_of(&mut s, id, "never reported working", |p| p.working);
    s.apply(Command::Key {
        id,
        code: Key::Enter,
        mods: Mods::default(),
    });
    tick_until_preview_of(&mut s, id, "never went idle", |p| !p.working);
    stub_mode(&dir, None);
    make_stale(&mut s, &dir, "claude", id);

    assert_eq!(upgrade_statuses(&mut s, id), Vec::<String>::new());
    // We have not ticked since the request, so we have yet to reap and relaunch.
    std::fs::remove_file(dir.join("bin").join("claude")).unwrap();
    let mut statuses = Vec::new();
    let failed = wait_until(Duration::from_secs(5), || {
        s.tick();
        statuses.extend(s.drain().into_iter().filter_map(|e| match e {
            Event::Status(m) => Some(m),
            _ => None,
        }));
        !statuses.is_empty()
    });
    assert!(failed, "the relaunch never ran");
    assert_eq!(
        statuses,
        vec!["upgrade failed: claude not found on PATH".to_string()]
    );
    assert!(view_of(&mut s, id).lifecycle.finished());
    assert_eq!(s.tasks[0].run, 0, "the failed relaunch must leave the row");

    install_agent_stub(&dir, &dir.join("bin"), "claude");
    s.apply(Command::Restart { id });
    let argv = stub_argv(&dir, 2);
    assert_eq!(argv.len(), 2, "{argv:#?}");
    assert!(argv[0].starts_with("--session-id "), "{argv:#?}");
    assert!(
        argv[1].starts_with(&format!("--resume {STUB_REGISTRY_ID} ")),
        "{argv:#?}"
    );
}

/// Refuse an upgrade when the agent reports a dialog only in its window title.
/// Check all three blocked Grok titles on the alternate screen and Omp's blocked
/// title on the primary screen, without OSC 7501 reports.
#[test]
fn upgrade_refuses_a_dialog_shown_only_in_the_title() {
    let set_title = |s: &mut Supervisor, id: u64, title: &str, text: &str| {
        s.apply(Command::Paste {
            id,
            bytes: format!("{title}\n").into_bytes(),
        });
        tick_until_preview_of(s, id, &format!("never showed {title:?}"), |p| {
            p.source == PreviewSource::Title && p.text == text
        });
    };

    let dir = scratch("upgrade_refuse_grok_title");
    let (mut s, id) = stub_fleet(&dir, "grok", Some("alt-titles"));
    make_stale(&mut s, &dir, "grok", id);
    for title in [
        "⚠ Action required - ⠙ - Running Write a.txt… - grok",
        "⠹ - Running Plan: Exit - grok",
        "⠼ - Waiting for answers: Do you prefer red or blue?… - grok",
    ] {
        // Set an idle title between dialogs so we observe each transition to blocked.
        set_title(&mut s, id, "Make a file - grok", "Make a file");
        set_title(&mut s, id, title, AWAITING_APPROVAL);
        assert_eq!(
            upgrade_statuses(&mut s, id),
            vec!["grok is blocked · upgrade when it's idle".to_string()],
            "{title:?}"
        );
        assert!(s.upgrades.is_empty(), "{title:?}: nothing may be pending");
    }

    let dir = scratch("upgrade_refuse_omp_title");
    let (mut s, id) = stub_fleet(&dir, "omp", Some("titles"));
    make_stale(&mut s, &dir, "omp", id);
    set_title(&mut s, id, "π ! List files", AWAITING_APPROVAL);
    assert_eq!(
        upgrade_statuses(&mut s, id),
        vec!["omp is blocked · upgrade when it's idle".to_string()]
    );
    assert!(s.upgrades.is_empty());
    assert!(!s.tasks[0].process.as_ref().unwrap().terminating());
}

/// Escalate to SIGKILL after the grace when the agent ignores SIGTERM, then relaunch.
#[test]
fn upgrade_kills_an_agent_that_ignores_term_then_relaunches() {
    let dir = scratch("upgrade_deaf");
    let (mut s, id) = stub_fleet(&dir, "claude", Some("deaf"));
    s.set_kill_grace(Duration::from_millis(100));
    stub_mode(&dir, None);
    make_stale(&mut s, &dir, "claude", id);
    assert_eq!(upgrade_statuses(&mut s, id), Vec::<String>::new());
    let statuses = tick_until_run(&mut s, id, 1);
    assert_eq!(statuses, vec!["upgraded claude".to_string()]);
    assert_eq!(stub_argv(&dir, 2).len(), 2);
}

/// Cancel the pending upgrade on `X`. Mark the task finished without relaunching.
#[test]
fn kill_during_a_pending_upgrade_leaves_the_task_dead() {
    let dir = scratch("upgrade_cancel");
    let (mut s, id) = stub_fleet(&dir, "claude", Some("deaf"));
    s.set_kill_grace(Duration::from_millis(100));
    make_stale(&mut s, &dir, "claude", id);
    assert_eq!(upgrade_statuses(&mut s, id), Vec::<String>::new());
    s.apply(Command::Kill { id });
    assert!(s.upgrades.is_empty(), "X voids the pending upgrade");
    wait_for_lifecycle(&mut s, id, Lifecycle::finished);
    // Check again after reaping for a late relaunch.
    s.tick();
    let _ = s.drain();
    assert_eq!(s.tasks[0].run, 0);
    assert_eq!(stub_argv(&dir, 1).len(), 1);
    assert_eq!(
        upgrade_statuses(&mut s, id),
        vec!["no upgrade available".to_string()]
    );
}

/// Keep the conversation ID chosen on `U` when the user cancels with `X`.
/// The stub deletes its registry record before it exits, so save the ID on the task
/// for recovery snapshots and reruns before terminating the process.
#[test]
fn kill_during_a_pending_upgrade_keeps_the_decided_conversation() {
    let dir = scratch("upgrade_cancel_resume");
    let (mut s, id) = stub_fleet(&dir, "claude", Some("turn"));
    tick_until_preview_of(&mut s, id, "never reported working", |p| p.working);
    s.apply(Command::Key {
        id,
        code: Key::Enter,
        mods: Mods::default(),
    });
    tick_until_preview_of(&mut s, id, "never went idle", |p| !p.working);
    stub_mode(&dir, None);
    make_stale(&mut s, &dir, "claude", id);

    // Hold the stub's exit until its TERM trap has deleted the registry record.
    let hold = dir.join("hold");
    std::fs::write(&hold, b"").unwrap();
    let pid = s.tasks[0].process.as_ref().unwrap().pid().unwrap();
    let record = dir.join(format!("claude-home/sessions/{pid}.json"));
    assert_eq!(upgrade_statuses(&mut s, id), Vec::<String>::new());
    assert!(
        wait_until(Duration::from_secs(5), || !record.exists()),
        "the stub never deleted its registry record"
    );
    s.apply(Command::Kill { id });
    assert!(s.upgrades.is_empty(), "X voids the pending upgrade");
    std::fs::remove_file(&hold).unwrap();
    wait_for_lifecycle(&mut s, id, Lifecycle::finished);
    assert_eq!(
        s.tasks[0].current_resume_id().as_deref(),
        Some(STUB_REGISTRY_ID),
        "a snapshot must save the decided ID, not the launch pin"
    );

    s.apply(Command::Restart { id });
    let argv = stub_argv(&dir, 2);
    assert_eq!(argv.len(), 2, "{argv:#?}");
    assert!(
        argv[1].starts_with(&format!("--resume {STUB_REGISTRY_ID} ")),
        "{argv:#?}"
    );
}

/// Tick once and return the flagship ids from the snapshot.
fn flagship_ids(s: &mut Supervisor) -> Vec<u64> {
    snapshot(s)
        .iter()
        .filter(|t| t.flagship)
        .map(|t| t.id)
        .collect()
}

/// Take the id from the `Spawned` acknowledgement without calling `tick` or `reap`.
fn spawned_id(s: &mut Supervisor) -> u64 {
    s.drain()
        .iter()
        .find_map(|e| match e {
            Event::Spawned { id } => Some(*id),
            _ => None,
        })
        .expect("spawn must ack with Spawned")
}

/// Replace the mark when marking a second task; clear it for `None`.
#[test]
fn flagship_marks_at_most_one() {
    let mut s = sup(24, 80);
    spawn(&mut s, "sleep 30", here());
    let a = spawned_id(&mut s);
    spawn(&mut s, "sleep 30", here());
    let b = spawned_id(&mut s);

    s.apply(Command::Flagship { id: Some(a) });
    assert_eq!(flagship_ids(&mut s), vec![a]);
    s.apply(Command::Flagship { id: Some(b) });
    assert_eq!(flagship_ids(&mut s), vec![b], "marking B must displace A");
    s.apply(Command::Flagship { id: None });
    assert_eq!(flagship_ids(&mut s), Vec::<u64>::new());
}

/// Clear the mark before the first snapshot after the flagship's exit.
#[test]
fn tick_clears_exited_flagship() {
    let mut s = sup(24, 80);
    spawn(&mut s, "sleep 30", here());
    let id = spawned_id(&mut s);
    s.apply(Command::Flagship { id: Some(id) });
    assert_eq!(flagship_ids(&mut s), vec![id]);

    s.apply(Command::Kill { id });
    let finished = wait_until(Duration::from_secs(5), || {
        let t = view_of(&mut s, id);
        assert!(
            !(t.flagship && t.finished_ago.is_some()),
            "a snapshot showed a finished flagship"
        );
        t.finished_ago.is_some()
    });
    assert!(finished, "the killed task never finished");
    assert_eq!(s.flagship, None);
}

/// Clear the stored flagship id after removal.
#[test]
fn tick_clears_removed_flagship() {
    let mut s = sup(24, 80);
    spawn(&mut s, "sleep 30", here());
    let id = spawned_id(&mut s);
    s.apply(Command::Flagship { id: Some(id) });
    assert_eq!(flagship_ids(&mut s), vec![id]);

    s.apply(Command::Remove { id });
    assert_eq!(flagship_ids(&mut s), Vec::<u64>::new());
    assert_eq!(s.flagship, None, "the removed id must not linger");
}

/// Exclude marks placed on already-finished tasks from snapshots.
#[test]
fn flagship_on_finished_task_never_surfaces() {
    let mut s = sup(24, 80);
    spawn(&mut s, "true", here());
    let id = spawned_id(&mut s);
    wait_for_lifecycle(&mut s, id, |l| l == Lifecycle::Ok);

    s.apply(Command::Flagship { id: Some(id) });
    assert!(!view_of(&mut s, id).flagship);
    assert_eq!(s.flagship, None);
}

/// Clear the flagship mark on `Restart`, even with exit latched in `rerun`
/// and a live replacement by the next tick. In that case, cleanup in `tick`
/// would be too late. Exit on the first run; on rerun, sleep after checking
/// for the marker file.
#[test]
fn rerun_clears_flagship() {
    let dir = scratch("rerun_flagship");
    let marker = dir.join("ran");
    let mut s = sup(24, 80);
    spawn(
        &mut s,
        format!(
            "test -f {m} || {{ touch {m}; exit 0; }}; sleep 30",
            m = marker.display()
        ),
        dir.to_path_buf(),
    );
    let id = spawned_id(&mut s);
    s.apply(Command::Flagship { id: Some(id) });

    // Do not tick until the restart is accepted, so exit must be latched in
    // `rerun`. Retry while the original task is still running.
    let rerun = wait_until(Duration::from_secs(5), || {
        s.apply(Command::Restart { id });
        !s.drain()
            .iter()
            .any(|e| matches!(e, Event::Status(m) if m.contains("still running")))
    });
    assert!(rerun, "the first run never exited");

    let t = view_of(&mut s, id);
    assert!(
        matches!(t.lifecycle, Lifecycle::Active | Lifecycle::Idle),
        "the replacement must be alive, got {:?}",
        t.lifecycle
    );
    assert!(!t.flagship, "rerun must clear the flagship");
    assert_eq!(s.flagship, None);
}

/// Schedule recovery after setting or clearing the flagship mark.
#[test]
fn flagship_mark_and_clear_arm_recovery() {
    let mut s = sup(24, 80);
    spawn(&mut s, "sleep 30", here());
    let id = spawned_id(&mut s);
    s.recovery.last_mutation = None; // Reset after spawning to test the mark in isolation.

    s.apply(Command::Flagship { id: Some(id) });
    assert!(take_dirty(&mut s), "marking must arm");
    s.apply(Command::Flagship { id: None });
    assert!(take_dirty(&mut s), "clearing must arm");
}

/// Session listings include recovery metadata in descending stem order.
#[test]
fn list_sessions_includes_recovery_snapshots_newest_first() {
    let dir = scratch("recovery_list_wire");
    let config = dir.join("config");
    let mut s = sup_ctx(config_ctx(&config, dir.to_path_buf(), &[]));

    let rec = config.join("sessions").join("recovery");
    let mut one = SessionConfig::new();
    one.insert("~/a".into(), vec![SessionEntry::literal("vim")]);
    let mut two = SessionConfig::new();
    two.insert(
        "~/a".into(),
        vec![SessionEntry::literal("vim"), SessionEntry::literal("top")],
    );
    session::save_recovery_in(
        &rec,
        "20260714-093015-11",
        "autosaved 2026-07-14 09:30",
        &one,
    )
    .unwrap();
    session::save_recovery_in(
        &rec,
        "20260715-070000-22",
        "autosaved 2026-07-15 07:00",
        &two,
    )
    .unwrap();

    s.apply(Command::ListSessions);
    let evs = s.drain();
    let (names, recovery) = evs
        .iter()
        .find_map(|e| match e {
            Event::Sessions { names, recovery } => Some((names, recovery)),
            _ => None,
        })
        .expect("a Sessions reply");
    assert!(names.is_empty(), "no recipes were saved; got {names:?}");
    let summary: Vec<(&str, &str, u32)> = recovery
        .iter()
        .map(|r| (r.stem.as_str(), r.label.as_str(), r.tasks))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("20260715-070000-22", "autosaved 2026-07-15 07:00", 2),
            ("20260714-093015-11", "autosaved 2026-07-14 09:30", 1),
        ],
        "snapshots must list newest first with labels and task counts"
    );
}

/// Recovery loading restores commands, groups, and names and reports success.
#[test]
fn load_recovery_materializes_the_fleet_and_notices() {
    let dir = scratch("recovery_load_wire");
    let config = dir.join("config");
    let mut s = sup_ctx(config_ctx(&config, dir.to_path_buf(), &[]));

    let mut cfg = SessionConfig::new();
    cfg.insert(
        dir.to_string_lossy().into_owned(),
        vec![
            SessionEntry {
                group: Some("api".into()),
                ..SessionEntry::literal("sleep 30")
            },
            SessionEntry {
                name: Some("web".into()),
                ..SessionEntry::literal("sleep 31")
            },
        ],
    );
    session::save_recovery_in(
        &config.join("sessions").join("recovery"),
        "20260714-093015-11",
        "autosaved 2026-07-14 09:30",
        &cfg,
    )
    .unwrap();

    s.apply(Command::LoadRecovery {
        stem: "20260714-093015-11".into(),
    });
    let evs = s.drain();
    assert!(
        evs.iter().any(|e| matches!(
            e,
            Event::Status(m) if m == "loaded recovery snapshot; save to name it"
        )),
        "a clean load must report exactly the rename-steering notice; got {evs:?}"
    );
    assert_eq!(s.tasks.len(), 2, "both snapshot commands must spawn");
    let by_cmd = |s: &Supervisor, cmd: &str| {
        let t = s
            .tasks
            .iter()
            .find(|t| t.command == cmd)
            .unwrap_or_else(|| panic!("task '{cmd}' missing after load"));
        (t.group.clone(), t.name.clone())
    };
    assert_eq!(by_cmd(&s, "sleep 30"), (Some("api".into()), None));
    assert_eq!(by_cmd(&s, "sleep 31"), (None, Some("web".into())));
}

/// Restore tags and the stored flagship on load. If a live task is already marked,
/// preserve that mark and admit the stored flagship as an unmarked task.
#[test]
fn load_applies_marks_and_a_live_flagship_wins() {
    let dir = scratch("load_marks");
    let config = dir.join("config");
    let mut s = sup_ctx(config_ctx(&config, dir.to_path_buf(), &[]));
    let cfg = SessionConfig::from([(
        dir.to_string_lossy().into_owned(),
        vec![
            SessionEntry {
                tagged: true,
                ..SessionEntry::literal("sleep 30")
            },
            SessionEntry {
                flagship: true,
                ..SessionEntry::literal("sleep 31")
            },
        ],
    )]);
    session::save_in(&config.join("sessions"), "marks", &cfg).unwrap();

    s.apply(Command::LoadSession {
        name: "marks".into(),
    });
    let views = snapshot(&mut s);
    let marks: Vec<(&str, bool, bool)> = views
        .iter()
        .map(|t| (t.command.as_str(), t.tagged, t.flagship))
        .collect();
    assert_eq!(
        marks,
        [("sleep 30", true, false), ("sleep 31", false, true)]
    );

    // Mark a directly spawned task, then load again to check that its mark is preserved.
    spawn(&mut s, "sleep 32", dir.to_path_buf());
    let live = snapshot(&mut s).last().unwrap().id;
    s.apply(Command::Flagship { id: Some(live) });
    s.apply(Command::LoadSession {
        name: "marks".into(),
    });
    let views = snapshot(&mut s);
    assert_eq!(views.len(), 5, "load is additive");
    let flagged: Vec<u64> = views.iter().filter(|t| t.flagship).map(|t| t.id).collect();
    assert_eq!(flagged, [live], "the live flagship must survive a load");
    assert!(
        views.iter().filter(|t| t.id > live).all(|t| !t.flagship),
        "a stored flagship must not displace the live one"
    );
    assert_eq!(
        views.iter().filter(|t| t.tagged).count(),
        2,
        "tags are restored on every load"
    );
}

/// Save `entries` for `dir` as `name` under `config`, load the recipe, and return the
/// drained events.
fn load_entries(
    s: &mut Supervisor,
    config: &Path,
    name: &str,
    dir: &Path,
    entries: Vec<SessionEntry>,
) -> Vec<Event> {
    let cfg = SessionConfig::from([(dir.to_string_lossy().into_owned(), entries)]);
    session::save_in(&config.join("sessions"), name, &cfg).unwrap();
    s.apply(Command::LoadSession { name: name.into() });
    s.drain()
}

/// A stopped literal entry.
fn stopped(cmd: &str) -> SessionEntry {
    SessionEntry {
        stopped: true,
        ..SessionEntry::literal(cmd)
    }
}

/// Whether `events` contains a status line equal to `msg`.
fn has_status(events: &[Event], msg: &str) -> bool {
    events
        .iter()
        .any(|e| matches!(e, Event::Status(m) if m == msg))
}

/// Load a stopped literal beside a live one. Restore the stopped entry without a
/// process or ages, with an empty frozen preview, and count it separately from
/// the spawned task. Start it with `r` under the same ID, with no old run to retire.
#[test]
fn load_restores_stopped_entries_as_rows_and_rerun_starts_them() {
    let dir = scratch("load_stopped");
    let config = dir.join("config");
    let mut s = sup_ctx(config_ctx(&config, dir.to_path_buf(), &[]));
    let evs = load_entries(
        &mut s,
        &config,
        "parked",
        &dir,
        vec![stopped("sleep 30"), SessionEntry::literal("sleep 31")],
    );
    assert!(
        has_status(&evs, "loaded 'parked': 1 task(s), 1 stopped"),
        "{evs:?}"
    );
    assert_eq!(s.tasks.len(), 2);
    let views = snapshot(&mut s);
    let (parked, live) = (&views[0], &views[1]);
    assert_eq!(parked.command, "sleep 30");
    assert_eq!(parked.lifecycle, Lifecycle::Stopped);
    assert_eq!(
        (parked.active_ago, parked.quiet_ago, parked.finished_ago),
        (None, None, None)
    );
    assert_eq!(
        parked.preview,
        Preview {
            frozen: true,
            ..Preview::floor(String::new())
        }
    );
    assert_eq!(live.lifecycle, Lifecycle::Active);
    assert!(live.active_ago.is_some());

    let id = parked.id;
    s.apply(Command::Restart { id });
    let v = view_of(&mut s, id);
    assert_ne!(v.lifecycle, Lifecycle::Stopped);
    assert!(v.active_ago.is_some());
    assert_eq!(s.tasks.len(), 2, "rerun keeps the row");
    assert!(s.graveyard.is_empty(), "a stopped row has no run to retire");
}

/// Ignore `Kill` on a stopped row, which has no run to retire; drop it on `Remove`.
#[test]
fn stopped_row_ignores_kill_and_removes_cleanly() {
    let dir = scratch("stopped_kill");
    let config = dir.join("config");
    let mut s = sup_ctx(config_ctx(&config, dir.to_path_buf(), &[]));
    load_entries(&mut s, &config, "one", &dir, vec![stopped("sleep 30")]);
    let id = first_id(&mut s);

    s.apply(Command::Kill { id });
    assert_eq!(view_of(&mut s, id).lifecycle, Lifecycle::Stopped);
    assert!(s.graveyard.is_empty());

    s.apply(Command::Remove { id });
    assert!(snapshot(&mut s).is_empty());
    assert!(s.graveyard.is_empty());
}

/// Count stopped rows against the task ceiling on load and subsequent spawns:
/// enforce the limit on the full list.
#[test]
fn stopped_rows_count_against_the_task_ceiling() {
    let dir = scratch("stopped_ceiling");
    let config = dir.join("config");
    let mut s = sup_ctx(config_ctx(&config, dir.to_path_buf(), &[]));
    s.set_max_tasks(1);
    let evs = load_entries(
        &mut s,
        &config,
        "cap",
        &dir,
        vec![stopped("sleep 30"), stopped("sleep 31")],
    );
    assert!(
        has_status(
            &evs,
            "loaded 'cap': 1 stopped, 1 skipped (missing dir, task limit, or command too long)"
        ),
        "{evs:?}"
    );
    assert_eq!(s.tasks.len(), 1);

    spawn(&mut s, "sleep 32", dir.to_path_buf());
    assert!(
        has_status(&s.drain(), "task limit reached (1), not spawning"),
        "a stopped row must hold the ceiling"
    );
}

/// Mark finished and restored tasks stopped in the recipe; leave live tasks unmarked.
#[test]
fn session_config_marks_tasks_without_a_live_process_stopped() {
    let dir = scratch("stopped_cfg");
    let config = dir.join("config");
    let mut s = sup_ctx(config_ctx(&config, dir.to_path_buf(), &[]));
    spawn(&mut s, "true", dir.to_path_buf());
    spawn(&mut s, "sleep 30", dir.to_path_buf());
    load_entries(&mut s, &config, "one", &dir, vec![stopped("sleep 31")]);
    wait_exited(&mut s, 1);

    let mut entries: Vec<(String, bool)> = s
        .session_config()
        .into_values()
        .flatten()
        .map(|e| match e.kind {
            EntryKind::Literal(cmd) => (cmd, e.stopped),
            EntryKind::Managed { .. } => unreachable!("every task here is literal"),
        })
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        [
            ("sleep 30".to_string(), false),
            ("sleep 31".to_string(), true),
            ("true".to_string(), true),
        ]
    );
}

/// Schedule recovery when latching an exit in `reap`, and only on that pass:
/// update the entry's `stopped` flag after exit, not when applying `Kill`.
#[test]
fn reap_arms_recovery_on_the_exit_transition_only() {
    let mut s = sup(24, 80);
    spawn(&mut s, "sleep 30", here());
    let id = first_id(&mut s);
    s.recovery.last_mutation = None; // Reset after the spawn and the tick in first_id.
    s.reap();
    assert!(!take_dirty(&mut s), "a reap with no exit must not arm");

    s.apply(Command::Kill { id });
    assert!(!take_dirty(&mut s), "Kill itself does not arm");
    wait_exited(&mut s, id);
    assert!(
        take_dirty(&mut s),
        "the reap that latches the exit must arm"
    );
    s.reap();
    assert!(!take_dirty(&mut s), "a later reap sees no transition");
}

/// Rewrite the recovery snapshot with `"stopped": true` after an exit, on the
/// debounce alone: use a cadence far beyond the test's budget.
#[test]
fn recovery_snapshot_marks_an_exited_task_stopped() {
    let dir = scratch("recovery_stopped");
    let config = dir.join("config");
    let mut s = recovery_sup(
        &config,
        dir.to_path_buf(),
        Duration::from_millis(100),
        Duration::from_secs(600),
    );
    spawn(&mut s, "sleep 30", dir.to_path_buf());
    let id = first_id(&mut s);
    assert!(
        wait_until(Duration::from_secs(5), || {
            s.tick();
            recovery_files(&config).len() == 1
        }),
        "the spawn snapshot never landed"
    );
    assert!(!recovery_text(&config).contains("\"stopped\": true"));

    s.apply(Command::Kill { id });
    wait_exited(&mut s, id);
    assert!(
        wait_until(Duration::from_secs(5), || {
            s.tick();
            recovery_text(&config).contains("\"stopped\": true")
        }),
        "the exit never reached the snapshot: {}",
        recovery_text(&config)
    );
}

/// Send an empty screen when watching a stopped task; allow the watch request.
#[test]
fn watching_a_stopped_task_yields_an_empty_screen() {
    let dir = scratch("stopped_watch");
    let config = dir.join("config");
    let mut s = sup_ctx(config_ctx(&config, dir.to_path_buf(), &[]));
    load_entries(&mut s, &config, "one", &dir, vec![stopped("sleep 30")]);
    let id = first_id(&mut s);
    watch(&mut s, id);
    s.tick();
    let screen = s
        .drain()
        .into_iter()
        .find_map(|e| match e {
            Event::Screen(v) => Some(v),
            _ => None,
        })
        .expect("a Screen for the watched stopped task");
    assert_eq!(
        screen,
        ScreenView {
            id,
            lines: Vec::new(),
            formatted: Vec::new(),
            cursor: (0, 0),
            hide_cursor: true,
            wants_mouse: false,
            alt_screen: false,
            alt_scroll: false,
            scrollback: 0,
        }
    );
}

/// Load a stopped managed entry without its binary on `PATH`: restore the row as
/// stopped. At rerun, refuse to start without the binary and preserve the stopped row.
#[test]
fn stopped_managed_entry_loads_without_its_binary() {
    let dir = scratch("stopped_managed");
    let config = dir.join("config");
    let mut s = sup_ctx(config_ctx(&config, dir.to_path_buf(), &[("PATH", "")]));
    let evs = load_entries(
        &mut s,
        &config,
        "agent",
        &dir,
        vec![SessionEntry {
            stopped: true,
            ..SessionEntry::managed("claude", None)
        }],
    );
    assert!(has_status(&evs, "loaded 'agent': 1 stopped"), "{evs:?}");
    let v = snapshot(&mut s).remove(0);
    assert!(v.managed);
    assert_eq!(v.command, "claude");
    assert_eq!(v.lifecycle, Lifecycle::Stopped);
    assert!(s.tasks[0].harness.is_some());

    s.apply(Command::Restart { id: v.id });
    let evs = s.drain();
    assert!(
        has_status(&evs, "claude not found on PATH, not spawning"),
        "{evs:?}"
    );
    assert_eq!(view_of(&mut s, v.id).lifecycle, Lifecycle::Stopped);
}

/// Rewrite the recovery snapshot with the tag after the debounce interval.
#[test]
fn recovery_snapshot_carries_a_tag() {
    let dir = scratch("recovery_tag");
    let config = dir.join("config");
    let mut s = recovery_sup(
        &config,
        dir.to_path_buf(),
        Duration::from_millis(100),
        Duration::from_secs(600),
    );
    spawn(&mut s, "sleep 30", dir.to_path_buf());
    let id = first_id(&mut s);
    assert!(
        wait_until(Duration::from_secs(5), || {
            s.tick();
            !recovery_files(&config).is_empty()
        }),
        "the first snapshot never landed"
    );
    assert!(
        !recovery_text(&config).contains("tagged"),
        "an unmarked fleet writes no mark field"
    );

    s.apply(Command::Tag { id, on: true });
    assert!(
        wait_until(Duration::from_secs(5), || {
            s.tick();
            recovery_text(&config).contains("\"tagged\": true")
        }),
        "the snapshot was never rewritten with the tag: {}",
        recovery_text(&config)
    );
}

/// Clear the mark and schedule recovery when latching the flagship's exit in `reap`.
/// Preserve the recovery schedule when nothing is cleared. Reap directly, without
/// ticking, to cover the detached daemon path.
#[test]
fn reap_clears_an_exited_flagship_and_arms_recovery() {
    let mut s = sup(24, 80);
    spawn(&mut s, "sleep 30", here());
    let id = first_id(&mut s);
    s.apply(Command::Flagship { id: Some(id) });
    assert!(take_dirty(&mut s), "Flagship must arm");
    s.reap();
    assert_eq!(
        s.flagship,
        Some(id),
        "a reap with nothing to clear keeps the mark"
    );
    assert!(
        !take_dirty(&mut s),
        "a reap with nothing to clear must not arm"
    );

    s.apply(Command::Kill { id });
    assert!(!take_dirty(&mut s), "Kill does not arm");
    wait_exited(&mut s, id);
    assert_eq!(
        s.flagship, None,
        "the reap that latches the exit clears the mark"
    );
    assert!(take_dirty(&mut s), "the clear must arm");
    s.reap();
    assert!(!take_dirty(&mut s), "arm only on the reap that clears");
}

/// Reap and run maintenance without ticking to match the detached daemon loop. Remove
/// the exited flagship's mark from the snapshot to avoid restoring it on the next load.
#[test]
fn detached_maintenance_drops_an_exited_flagship_from_the_snapshot() {
    let dir = scratch("detached_mark");
    let config = dir.join("config");
    let mut s = recovery_sup(
        &config,
        dir.to_path_buf(),
        Duration::from_millis(100),
        Duration::from_secs(600),
    );
    spawn(&mut s, "sleep 30", dir.to_path_buf());
    let id = first_id(&mut s);
    s.apply(Command::Flagship { id: Some(id) });
    assert!(
        wait_until(Duration::from_secs(5), || {
            s.recovery_maintenance();
            recovery_files(&config).len() == 1
                && recovery_text(&config).contains("\"flagship\": true")
        }),
        "the marked snapshot never landed"
    );

    s.apply(Command::Kill { id });
    wait_exited(&mut s, id);
    assert!(
        wait_until(Duration::from_secs(5), || {
            s.recovery_maintenance();
            !recovery_text(&config).contains("\"flagship\": true")
        }),
        "detached maintenance kept the exited flagship: {}",
        recovery_text(&config)
    );
}

/// Restore a stored flagship when loading after removal and before reaping. The old ID
/// is still set, but no live task is marked.
#[test]
fn load_flagship_is_not_blocked_by_a_removed_holder() {
    let dir = scratch("load_stale_flagship");
    let config = dir.join("config");
    let mut s = sup_ctx(config_ctx(&config, dir.to_path_buf(), &[]));
    let cfg = SessionConfig::from([(
        dir.to_string_lossy().into_owned(),
        vec![SessionEntry {
            flagship: true,
            ..SessionEntry::literal("sleep 31")
        }],
    )]);
    session::save_in(&config.join("sessions"), "flag", &cfg).unwrap();

    spawn(&mut s, "sleep 30", dir.to_path_buf());
    let id = first_id(&mut s);
    s.apply(Command::Flagship { id: Some(id) });
    s.apply(Command::Remove { id });
    assert_eq!(
        s.flagship,
        Some(id),
        "premise: Remove leaves the id behind until a reap"
    );

    s.apply(Command::LoadSession {
        name: "flag".into(),
    });
    let views = snapshot(&mut s);
    assert_eq!(views.len(), 1, "the removed task is gone");
    assert!(
        views[0].flagship,
        "a stale holder must not suppress the stored mark"
    );
}

/// Unknown and path-shaped recovery stems fail without spawning tasks.
#[test]
fn load_recovery_refuses_unknown_and_traversal_stems() {
    let dir = scratch("recovery_load_refuse");
    let config = dir.join("config");
    let mut s = sup_ctx(config_ctx(&config, dir.to_path_buf(), &[]));

    s.apply(Command::LoadRecovery {
        stem: "20990101-000000-1".into(),
    });
    assert!(
        s.drain().iter().any(|e| matches!(
            e,
            Event::Status(m) if m == "recovery snapshot '20990101-000000-1' not found"
        )),
        "an unknown stem must read as not-found"
    );

    s.apply(Command::LoadRecovery {
        stem: "../x".into(),
    });
    assert!(
        s.drain().iter().any(|e| matches!(
            e,
            Event::Status(m) if m.starts_with("recovery snapshot '../x' failed to load:")
        )),
        "a traversal stem must be refused, not probed"
    );
    assert!(s.tasks.is_empty(), "refused loads must spawn nothing");
}

/// Debouncing coalesces a mutation burst into one complete snapshot.
#[test]
fn recovery_debounce_coalesces_a_mutation_burst() {
    let dir = scratch("recovery_debounce");
    let config = dir.join("config");
    let mut s = recovery_sup(
        &config,
        dir.to_path_buf(),
        Duration::from_millis(500),
        Duration::from_secs(600),
    );
    spawn(&mut s, "sleep 30", dir.to_path_buf());
    spawn(&mut s, "sleep 31", dir.to_path_buf());
    spawn(&mut s, "sleep 32", dir.to_path_buf());
    s.tick();
    assert!(
        recovery_files(&config).is_empty(),
        "a write inside the debounce window defeats coalescing"
    );

    assert!(
        wait_until(Duration::from_secs(5), || {
            s.tick();
            !recovery_files(&config).is_empty()
        }),
        "the debounced snapshot never landed"
    );
    let files = recovery_files(&config);
    assert_eq!(
        files.len(),
        1,
        "a burst must produce one snapshot: {files:?}"
    );
    let text =
        std::fs::read_to_string(config.join("sessions").join("recovery").join(&files[0])).unwrap();
    for cmd in ["sleep 30", "sleep 31", "sleep 32"] {
        assert!(text.contains(cmd), "snapshot must carry {cmd:?}: {text}");
    }
    assert!(!take_dirty(&mut s), "a completed pass clears the flag");
}

/// Empty fleets do not create or replace recovery snapshots.
#[test]
fn recovery_empty_fleet_never_writes() {
    let dir = scratch("recovery_empty");
    let config = dir.join("config");
    let mut s = recovery_sup(
        &config,
        dir.to_path_buf(),
        Duration::from_millis(100),
        Duration::from_millis(200),
    );
    // Cadence passes do not snapshot an initially empty fleet.
    assert!(
        !wait_until(Duration::from_millis(600), || {
            s.tick();
            !recovery_files(&config).is_empty()
        }),
        "an idle empty fleet must never write"
    );

    // Remove the only task before the debounced pass runs.
    spawn(&mut s, "sleep 30", dir.to_path_buf());
    let id = s.tasks[0].id;
    s.apply(Command::Remove { id });
    assert!(
        !wait_until(Duration::from_millis(600), || {
            s.tick();
            !recovery_files(&config).is_empty()
        }),
        "a fleet emptied before the pass must never write"
    );
}

/// Persistent write failures emit one notice and do not interrupt supervision.
#[test]
fn recovery_write_failure_notices_once_and_keeps_supervising() {
    let dir = scratch("recovery_fail");
    let config = dir.join("config");
    // A plain file where `recovery/` must go fails every write attempt.
    std::fs::create_dir_all(config.join("sessions")).unwrap();
    std::fs::write(config.join("sessions").join("recovery"), "not a dir").unwrap();
    let mut s = recovery_sup(
        &config,
        dir.to_path_buf(),
        Duration::from_millis(10),
        Duration::from_millis(50),
    );
    spawn(&mut s, "sleep 30", dir.to_path_buf());

    // Count notices across several debounce and cadence intervals.
    let mut notices = 0usize;
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        s.tick();
        notices += s
            .drain()
            .iter()
            .filter(|e| matches!(e, Event::Status(m) if m.contains("recovery snapshot failed")))
            .count();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(notices, 1, "persistent failure must notice exactly once");
    assert_eq!(
        snapshot(&mut s).len(),
        1,
        "a failing writer must never disturb supervision"
    );
}

/// Detached recovery maintenance writes without queuing client events.
#[test]
fn recovery_maintenance_writes_detached_and_queues_nothing() {
    let dir = scratch("recovery_detached");
    let config = dir.join("config");
    let mut s = recovery_sup(
        &config,
        dir.to_path_buf(),
        Duration::from_millis(50),
        Duration::from_secs(600),
    );
    spawn(&mut s, "sleep 30", dir.to_path_buf());
    // Discard `Spawned`; this test isolates events queued by maintenance.
    let _ = s.drain();
    // Match the daemon's detached reap-and-maintain loop.
    assert!(
        wait_until(Duration::from_secs(5), || {
            s.reap();
            s.recovery_maintenance();
            !recovery_files(&config).is_empty()
        }),
        "the detached maintenance pass never wrote"
    );
    assert!(
        s.drain().is_empty(),
        "the idle path must not queue events; nothing drains them"
    );
}

/// Deduplication treats the destination root as part of snapshot identity.
#[test]
fn recovery_dedup_is_per_destination_root() {
    let dir = scratch("recovery_root_switch");
    let (config_a, config_b) = (dir.join("cfg_a"), dir.join("cfg_b"));
    let mut s = recovery_sup(
        &config_a,
        dir.to_path_buf(),
        Duration::from_millis(50),
        Duration::from_secs(600),
    );
    spawn(&mut s, "sleep 30", dir.to_path_buf());
    assert!(
        wait_until(Duration::from_secs(5), || {
            s.recovery_maintenance();
            !recovery_files(&config_a).is_empty()
        }),
        "root A never received the first snapshot"
    );

    // Move the unchanged recipe to a new destination and arm recovery.
    s.set_launch_context(config_ctx(&config_b, dir.to_path_buf(), &[]));
    s.recovery.last_mutation = Some(Instant::now());
    assert!(
        wait_until(Duration::from_secs(5), || {
            s.recovery_maintenance();
            !recovery_files(&config_b).is_empty()
        }),
        "an unchanged recipe must still write to a root without a snapshot"
    );
    assert!(
        !recovery_files(&config_a).is_empty(),
        "the old root keeps its snapshot"
    );
}

/// A failed write remains eligible for a later cadence retry.
#[test]
fn recovery_failed_write_retries_until_success() {
    let dir = scratch("recovery_retry");
    let config = dir.join("config");
    // A plain file at the recovery path blocks the first write.
    std::fs::create_dir_all(config.join("sessions")).unwrap();
    std::fs::write(config.join("sessions").join("recovery"), "not a dir").unwrap();
    let mut s = recovery_sup(
        &config,
        dir.to_path_buf(),
        Duration::from_millis(10),
        Duration::from_millis(50),
    );
    spawn(&mut s, "sleep 30", dir.to_path_buf());
    assert!(
        wait_until(Duration::from_secs(5), || {
            s.recovery_maintenance();
            s.recovery.failing
        }),
        "the blocked root never produced a failed pass"
    );
    assert!(
        s.recovery.last_written.is_none(),
        "a failed write must not advance the dedup record"
    );

    // Remove the blocker; a cadence pass retries the unchanged content.
    std::fs::remove_file(config.join("sessions").join("recovery")).unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || {
            s.recovery_maintenance();
            !recovery_files(&config).is_empty()
        }),
        "the cadence never retried after the root became writable"
    );
    assert!(!s.recovery.failing, "a successful write clears the latch");
}

/// A cadence pass recreates a missing snapshot even when its recipe is unchanged.
#[test]
fn recovery_rewrites_after_a_sibling_prune_deletes_the_snapshot() {
    let dir = scratch("recovery_sibling_prune");
    let config = dir.join("config");
    let mut s = recovery_sup(
        &config,
        dir.to_path_buf(),
        Duration::from_millis(50),
        Duration::from_millis(100),
    );
    spawn(&mut s, "sleep 30", dir.to_path_buf());
    assert!(
        wait_until(Duration::from_secs(5), || {
            s.recovery_maintenance();
            !recovery_files(&config).is_empty()
        }),
        "the first snapshot never landed"
    );

    // Remove the snapshot without changing the recipe or deduplication state.
    let rec = config.join("sessions").join("recovery");
    for name in recovery_files(&config) {
        std::fs::remove_file(rec.join(name)).unwrap();
    }

    // No mutation arms the debounce; cadence alone must recreate the file.
    assert!(
        wait_until(Duration::from_secs(5), || {
            s.recovery_maintenance();
            !recovery_files(&config).is_empty()
        }),
        "an unchanged recipe must rewrite an externally deleted snapshot"
    );
}

#[path = "supervisor_capture_tests.rs"]
mod capture;
