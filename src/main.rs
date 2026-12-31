#![forbid(unsafe_code)]
// Default to private. Use `pub(super)` when callers stay within the parent
// module's subtree, and `pub` when they need a broader scope. Every module here
// is private to this binary, so `pub` already means crate-visible; Clippy rejects
// redundant `pub(crate)`.
#![warn(clippy::redundant_pub_crate)]

//! `fleetcom`: a fleet-view supervisor for shell commands and managed agents. Each
//! task runs in its own PTY; the dashboard groups them by status, and you can
//! peek at, attach to, and background any of them.

// fleetcom requires Unix PTYs, domain sockets, and process-group signaling.
#[cfg(not(unix))]
compile_error!("fleetcom supports Unix platforms only.");

// Terminal-attached client.
mod app;
mod editbuf;
mod selection;
mod ui;

// Task lifecycle and dashboard-preview core.
mod core;
mod preview;
mod supervisor;
mod task;

// Daemon transport, sessions, and wire protocol.
mod daemon;
mod frame;
mod protocol;
mod session;
mod transport;

mod format;
mod harness;
mod path;
mod terminal;

// Shared test scaffolding.
#[cfg(test)]
mod testutil;

pub use terminal::{ansi, emulator, input};

use std::{
    io::{self, IsTerminal},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crossterm::{
    cursor::{Hide, Show},
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    style::Print,
    terminal::{
        Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
        enable_raw_mode, size, supports_keyboard_enhancement,
    },
};

use app::App;

/// Whether `PushKeyboardEnhancementFlags` actually executed, so restore pops
/// only what setup pushed. A static atomic because the panic hook is installed
/// before the terminal is touched and can fire on any thread; the hook and
/// `TerminalGuard` read the same source of truth. Only atomicity matters here
/// (the flag orders nothing else), so `Relaxed` suffices.
static KITTY_PUSHED: AtomicBool = AtomicBool::new(false);

const USAGE: &str = "\
fleetcom - a fleet-view supervisor for shell commands and managed agents

Usage:
  fleetcom [<session>]               connect to the daemon (autostarting it),
                                     optionally loading a saved session
  fleetcom --foreground [<session>]  run without a daemon; tasks die on quit
  fleetcom --kill                    kill the daemon and every task it owns
  fleetcom --daemon                  run the daemon (internal; the first
                                     fleetcom starts it automatically)
  fleetcom --codex-notify-v1 <json>  record a codex turn (internal; the
                                     injected notify script runs it)
  fleetcom --agy-state-v1 <pid>      record an agy conversation ID from stdin
                                     (internal, for the injected title command)

Options:
  -h, --help            print this help
  -V, --version         print the version
  --scrollback <lines>  per-task terminal scrollback in lines
                        (default 2000, max 100000, 0 disables)
";

/// What a command line asks for, one variant per mutually-exclusive mode.
/// Encoding the modes as variants (not independent bools) makes conflicting
/// flags unrepresentable past the parser.
#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Help,
    Version,
    Daemon,
    Kill,
    /// `--codex-notify-v1 <payload>`: validate one notification JSON from the injected
    /// codex notify script.
    CodexNotify(String),
    /// For `--agy-state-v1 <pid>`, validate the session JSON from stdin. Use the PID of
    /// the agy process that invoked the title command.
    AgyState(String),
    Client {
        foreground: bool,
        session: Option<String>,
        /// Validated `--scrollback` value; resolution clamps it later.
        scrollback: Option<usize>,
    },
}

/// Parse the command line. Errors on an unrecognized flag, a second session
/// name, or a flag combination with no coherent meaning. `--help`/`--version`
/// win over everything else, per convention.
fn parse_args(args: &[String]) -> Result<Invocation, String> {
    let (mut daemon, mut kill, mut foreground) = (false, false, false);
    let mut session: Option<String> = None;
    let mut scrollback: Option<usize> = None;
    let mut notify: Option<String> = None;
    let mut state: Option<String> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => return Ok(Invocation::Help),
            "-V" | "--version" => return Ok(Invocation::Version),
            "--daemon" => daemon = true,
            "--kill" => kill = true,
            "--codex-notify-v1" => {
                // Take the payload verbatim. JSON cannot begin with `-`; reject a
                // flag-shaped value later as non-JSON.
                let v = it
                    .next()
                    .ok_or_else(|| "--codex-notify-v1 requires a value".to_string())?;
                notify = Some(v.clone());
            }
            "--agy-state-v1" => {
                // Defer validation of the positive decimal PID to `record_state`.
                let v = it
                    .next()
                    .ok_or_else(|| "--agy-state-v1 requires a value".to_string())?;
                state = Some(v.clone());
            }
            "--foreground" => foreground = true,
            "--scrollback" => {
                let v = it
                    .next()
                    .ok_or_else(|| "--scrollback requires a value".to_string())?;
                scrollback = Some(
                    v.parse()
                        .map_err(|_| format!("invalid --scrollback value '{v}'"))?,
                );
            }
            f if f.starts_with('-') => return Err(format!("unrecognized flag '{f}'")),
            name => {
                if session.is_some() {
                    return Err(format!(
                        "unexpected argument '{name}' (one session name max)"
                    ));
                }
                session = Some(name.to_string());
            }
        }
    }
    let client = foreground || session.is_some() || scrollback.is_some();
    if daemon && (kill || notify.is_some() || state.is_some() || client) {
        return Err("--daemon takes no other arguments".to_string());
    }
    if kill && (notify.is_some() || state.is_some() || client) {
        return Err("--kill takes no other arguments".to_string());
    }
    if notify.is_some() && (state.is_some() || client) {
        return Err("--codex-notify-v1 takes no other arguments".to_string());
    }
    if state.is_some() && client {
        return Err("--agy-state-v1 takes no other arguments".to_string());
    }
    match (daemon, kill, notify, state) {
        (true, ..) => Ok(Invocation::Daemon),
        (_, true, ..) => Ok(Invocation::Kill),
        (_, _, Some(payload), _) => Ok(Invocation::CodexNotify(payload)),
        (.., Some(pid)) => Ok(Invocation::AgyState(pid)),
        _ => Ok(Invocation::Client {
            foreground,
            session,
            scrollback,
        }),
    }
}

/// Format a fatal error with the program prefix and its `Display` form.
fn error_line(e: impl std::fmt::Display) -> String {
    format!("fleetcom: {e}")
}

/// Read a path from this process's environment for the internal capture modes.
fn env_path(key: &str) -> Option<std::path::PathBuf> {
    std::env::var_os(key).map(Into::into)
}

fn main() {
    // Present propagated errors consistently and exit with failure.
    if let Err(e) = run() {
        eprintln!("{}", error_line(&e));
        std::process::exit(1);
    }
}

/// Run the program; `main` presents errors returned from this boundary.
fn run() -> io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (foreground, session, scrollback) = match parse_args(&args) {
        Ok(Invocation::Help) => {
            print!("{USAGE}");
            return Ok(());
        }
        Ok(Invocation::Version) => {
            println!("fleetcom {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        // Daemon mode is headless: no terminal setup, just serve the socket.
        Ok(Invocation::Daemon) => return daemon::run_daemon(),
        // `fleetcom --kill`: tell a running daemon to kill everything and exit.
        Ok(Invocation::Kill) => return daemon::run_kill(),
        // Validate the codex notification without terminal setup or output. Exit 1 on
        // refusal; the calling script ignores this informational status.
        Ok(Invocation::CodexNotify(payload)) => {
            if harness::record_arrival(&payload, &env_path).is_none() {
                std::process::exit(1);
            }
            return Ok(());
        }
        // Validate the session JSON without printing anything. Otherwise, the user would
        // see our stdout in the terminal title.
        Ok(Invocation::AgyState(pid)) => {
            if harness::record_state(&pid, io::stdin().lock(), &env_path).is_none() {
                std::process::exit(1);
            }
            return Ok(());
        }
        Ok(Invocation::Client {
            foreground,
            session,
            scrollback,
        }) => (foreground, session, scrollback),
        Err(e) => {
            eprintln!("{}", error_line(e));
            eprintln!("try 'fleetcom --help'");
            std::process::exit(2);
        }
    };

    daemon::check_runtime_dir()?;

    // The interactive client requires stdout for terminal frames. Headless
    // and informational modes return before this check.
    if !io::stdout().is_terminal() {
        return Err(io::Error::other("stdout is not a terminal"));
    }

    // Install the value before constructing or autostarting a supervisor.
    if let Some(lines) = scrollback {
        supervisor::set_scrollback_flag(lines);
    }

    install_panic_hook();

    let (cols, rows) = size()?;
    // Connect *before* raw mode / alternate screen: the handshake can wait for
    // another client to detach, and the plain terminal is where its waiting
    // notice prints readably and Ctrl-C still aborts. Failures report without
    // any restore dance. `--foreground` runs the core in-process instead.
    let mut app = if foreground {
        App::new_foreground(rows, cols)
    } else {
        App::connect(rows, cols)
            .map_err(|e| io::Error::other(format!("could not reach the daemon: {e}")))?
    };

    // Keep SIGINT's default behavior while a connection is waiting, then route
    // signals through the app before raw mode requires terminal restoration.
    install_signal_handlers(app.signal_flag())?;

    let mut out = io::stdout();
    enable_raw_mode()?;
    // Armed the moment raw mode is on: every exit past this point (the `?`s
    // below, a panic unwind, the normal return) must restore the terminal,
    // or the shell is left in raw mode with a hidden cursor. The panic hook
    // covers panics only, not `Err` returns.
    let guard = TerminalGuard;
    // Probe for the kitty keyboard protocol before entering the alternate
    // screen: the query round-trips through the tty, and raw mode (just
    // enabled) is what keeps the reply out of the line discipline. `false` on
    // any error: degrade to plain Enter, never to broken input.
    let kitty = supports_keyboard_enhancement().unwrap_or(false);
    // Read the size again: the wait for the daemon has no time limit, and a resize
    // during it is not reported. crossterm installs its SIGWINCH handler when its event
    // source is first used, by the probe above, so any later resize arrives as an event.
    if let Ok((new_cols, new_rows)) = size()
        && (new_cols, new_rows) != (cols, rows)
    {
        app.on_resize(new_rows, new_cols);
    }
    execute!(out, EnterAlternateScreen, Clear(ClearType::All), Hide)?;
    // Keyboard enhancement distinguishes modified Enter; bracketed paste
    // delivers the clipboard as one event. Keyboard flags are screen-specific,
    // so enable them after entering the alternate screen. Mouse capture is
    // managed by `App::sync_input_modes`. Save and enable alternate scroll
    // and focus reporting; restoration occurs in `restore_terminal`.
    if kitty {
        execute!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
        // Recorded only after the execute succeeds: restore mirrors what
        // setup actually did, not what it attempted.
        KITTY_PUSHED.store(true, Ordering::Relaxed);
    }
    execute!(
        out,
        EnableBracketedPaste,
        Print("\x1b[?1007s\x1b[?1007h\x1b[?1004s\x1b[?1004h")
    )?;
    // `fleetcom [--foreground] <session>` loads that session at startup; the
    // result shows in the status line.
    if let Some(name) = &session {
        app.load_session(name);
    }
    let result = app.run(&mut out);

    // Consuming the guard restores here, at the same point the happy path
    // always restored; the drop-on-unwind path exists for the `?`s above.
    drop(guard);
    result
}

/// Restores the terminal when dropped. Constructed only after
/// `enable_raw_mode` succeeds: before that there is nothing to undo.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal(&mut io::stdout());
    }
}

/// Restore terminal modes changed by the application. Cleanup is best-effort
/// so a failed terminal write does not prevent raw mode from being disabled.
///
/// May run twice: on a panic the hook restores first (so the message prints
/// on the normal screen), then `TerminalGuard`'s drop restores again during
/// unwind. Every step tolerates the repeat (leaving the alternate screen
/// twice, disabling raw mode twice, and popping past an empty kitty stack are
/// all no-ops or ignored), so don't "fix" the double restore by dropping one.
fn restore_terminal(out: &mut io::Stdout) {
    let _ = emit_restore_sequences(out, KITTY_PUSHED.load(Ordering::Relaxed));
    let _ = disable_raw_mode();
}

/// Emit the escape sequences that undo terminal setup, mirroring what setup
/// actually did: the keyboard-enhancement pop only if the flags were pushed.
/// `disable_raw_mode` lives in `restore_terminal`, not here: it mutates
/// process-global tty state, and this function stays a pure emission so tests
/// can drive it against a buffer.
fn emit_restore_sequences(out: &mut impl io::Write, kitty_pushed: bool) -> io::Result<()> {
    if kitty_pushed {
        execute!(out, PopKeyboardEnhancementFlags)?;
    }
    execute!(
        out,
        DisableMouseCapture,
        DisableBracketedPaste,
        Print("\x1b[?1007r\x1b[?1004r"),
        Show,
        LeaveAlternateScreen
    )
}

/// Route external termination signals (SIGTERM/SIGHUP/SIGINT) into a quit
/// flag so the observing loop runs its normal teardown: the client restores
/// the terminal instead of dying in raw mode, and the daemon kills its tasks
/// cleanly. `flag::register` only stores into an atomic, so it stays within
/// `#![forbid(unsafe_code)]`.
pub fn install_signal_handlers(flag: Arc<AtomicBool>) -> io::Result<()> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    signal_hook::flag::register(SIGTERM, Arc::clone(&flag))?;
    signal_hook::flag::register(SIGHUP, Arc::clone(&flag))?;
    signal_hook::flag::register(SIGINT, flag)?;
    Ok(())
}

/// Restore the terminal on panic. Otherwise a crash leaves the user in raw
/// mode on the alternate screen with no cursor. Restoring *before* the
/// default hook is what puts the panic message on the normal screen instead
/// of the vanishing alternate screen.
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal(&mut io::stdout());
        default(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Invocation, String> {
        let owned: Vec<String> = args.iter().map(ToString::to_string).collect();
        parse_args(&owned)
    }

    #[test]
    fn plain_and_session_invocations() {
        assert_eq!(
            parse(&[]),
            Ok(Invocation::Client {
                foreground: false,
                session: None,
                scrollback: None
            })
        );
        assert_eq!(
            parse(&["work"]),
            Ok(Invocation::Client {
                foreground: false,
                session: Some("work".into()),
                scrollback: None
            })
        );
        assert_eq!(
            parse(&["--foreground", "work"]),
            Ok(Invocation::Client {
                foreground: true,
                session: Some("work".into()),
                scrollback: None
            })
        );
    }

    /// `--scrollback` accepts a nonnegative integer and rejects invalid input.
    #[test]
    fn scrollback_flag_parses_and_rejects() {
        assert_eq!(
            parse(&["--scrollback", "5000"]),
            Ok(Invocation::Client {
                foreground: false,
                session: None,
                scrollback: Some(5000)
            })
        );
        assert_eq!(
            parse(&["--scrollback", "0", "work"]),
            Ok(Invocation::Client {
                foreground: false,
                session: Some("work".into()),
                scrollback: Some(0)
            })
        );
        assert!(parse(&["--scrollback", "garbage"]).is_err());
        assert!(parse(&["--scrollback"]).is_err());
        assert!(parse(&["--scrollback", "-5"]).is_err());
        assert!(parse(&["--daemon", "--scrollback", "5000"]).is_err());
        assert!(parse(&["--kill", "--scrollback", "5000"]).is_err());
    }

    #[test]
    fn modes_parse() {
        assert_eq!(parse(&["--daemon"]), Ok(Invocation::Daemon));
        assert_eq!(parse(&["--kill"]), Ok(Invocation::Kill));
        assert_eq!(
            parse(&["--codex-notify-v1", r#"{"type":"agent-turn-complete"}"#]),
            Ok(Invocation::CodexNotify(
                r#"{"type":"agent-turn-complete"}"#.into()
            ))
        );
        assert_eq!(
            parse(&["--agy-state-v1", "4242"]),
            Ok(Invocation::AgyState("4242".into()))
        );
        assert_eq!(parse(&["-h"]), Ok(Invocation::Help));
        assert_eq!(parse(&["--help"]), Ok(Invocation::Help));
        assert_eq!(parse(&["-V"]), Ok(Invocation::Version));
        assert_eq!(parse(&["--version"]), Ok(Invocation::Version));
    }

    /// A flag typo must be an error, never silently ignored: `--foregroud`
    /// silently connecting to the daemon changes what `Q` kills.
    #[test]
    fn unknown_flags_are_rejected() {
        assert!(parse(&["--foregroud"]).is_err());
        assert!(parse(&["-x"]).is_err());
        assert!(parse(&["--daemonize"]).is_err());
    }

    /// Help/version win even alongside other (even invalid) mode flags.
    #[test]
    fn help_and_version_win() {
        assert_eq!(parse(&["--daemon", "--help"]), Ok(Invocation::Help));
        assert_eq!(parse(&["--kill", "-V"]), Ok(Invocation::Version));
    }

    #[test]
    fn conflicting_modes_are_rejected() {
        assert!(parse(&["--daemon", "--kill"]).is_err());
        assert!(parse(&["--daemon", "work"]).is_err());
        assert!(parse(&["--daemon", "--foreground"]).is_err());
        assert!(parse(&["--kill", "--foreground"]).is_err());
        assert!(parse(&["--kill", "work"]).is_err());
    }

    /// Accept only the notify payload. Reject a missing value, another mode, a session
    /// name, or a client flag, in either argument order.
    #[test]
    fn codex_notify_mode_takes_only_its_payload() {
        assert!(parse(&["--codex-notify-v1"]).is_err());
        for other in ["--daemon", "--kill", "--foreground", "work"] {
            assert!(
                parse(&["--codex-notify-v1", "{}", other]).is_err(),
                "{other}"
            );
            assert!(
                parse(&[other, "--codex-notify-v1", "{}"]).is_err(),
                "{other}"
            );
        }
        assert!(parse(&["--codex-notify-v1", "{}", "--scrollback", "5"]).is_err());
        assert!(parse(&["--scrollback", "5", "--codex-notify-v1", "{}"]).is_err());
        assert_eq!(
            parse(&["--help", "--codex-notify-v1", "{}"]),
            Ok(Invocation::Help)
        );
    }

    /// Accept only the PID. Reject a missing value, another mode, a session name, or a
    /// client flag, in either argument order.
    #[test]
    fn agy_state_mode_takes_only_its_pid() {
        assert!(parse(&["--agy-state-v1"]).is_err());
        for other in ["--daemon", "--kill", "--foreground", "work"] {
            assert!(
                parse(&["--agy-state-v1", "4242", other]).is_err(),
                "{other}"
            );
            assert!(
                parse(&[other, "--agy-state-v1", "4242"]).is_err(),
                "{other}"
            );
        }
        for other in [["--scrollback", "5"], ["--codex-notify-v1", "{}"]] {
            assert!(
                parse(&["--agy-state-v1", "4242", other[0], other[1]]).is_err(),
                "{other:?}"
            );
            assert!(
                parse(&[other[0], other[1], "--agy-state-v1", "4242"]).is_err(),
                "{other:?}"
            );
        }
        assert_eq!(
            parse(&["--help", "--agy-state-v1", "4242"]),
            Ok(Invocation::Help)
        );
    }

    #[test]
    fn second_session_name_is_rejected() {
        assert!(parse(&["one", "two"]).is_err());
    }

    /// Fatal error lines use the program prefix and `Display` representation.
    #[test]
    fn error_line_prefixes_display_form() {
        let e = io::Error::new(io::ErrorKind::TimedOut, "daemon did not exit after SIGTERM");
        assert_eq!(
            error_line(&e),
            "fleetcom: daemon did not exit after SIGTERM"
        );
        assert_eq!(
            error_line("stdout is not a terminal"),
            "fleetcom: stdout is not a terminal"
        );
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    /// Render a single crossterm command to bytes, so the assertions below
    /// track crossterm's actual encoding instead of hardcoding it.
    fn encode(cmd: impl crossterm::Command) -> Vec<u8> {
        let mut buf = Vec::new();
        execute!(buf, cmd).unwrap();
        buf
    }

    /// Restore must mirror setup: the keyboard-enhancement pop is emitted
    /// only when the flags were pushed, and its absence must not take the
    /// rest of the restore down with it.
    #[test]
    fn restore_pops_kitty_flags_only_when_pushed() {
        let pop = encode(PopKeyboardEnhancementFlags);

        let mut pushed = Vec::new();
        emit_restore_sequences(&mut pushed, true).unwrap();
        let mut unpushed = Vec::new();
        emit_restore_sequences(&mut unpushed, false).unwrap();

        assert!(contains(&pushed, &pop));
        assert!(!contains(&unpushed, &pop));

        // Both variants still emit the full remaining restore.
        let leave = encode(LeaveAlternateScreen);
        let show = encode(Show);
        for out in [&pushed, &unpushed] {
            assert!(contains(out, &leave));
            assert!(contains(out, &show));
            // Alternate-scroll and focus-reporting restores are raw Prints,
            // not crossterm commands.
            assert!(contains(out, b"\x1b[?1007r"));
            assert!(contains(out, b"\x1b[?1004r"));
        }
    }
}
