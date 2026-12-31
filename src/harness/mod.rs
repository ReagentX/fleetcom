//! Save an agent's conversation ID to resume it later; without the ID, relaunching may
//! start a new conversation. Capture and validate the ID through the harness, then build
//! the argv to open or resume it.
//!
//! Build managed launches from an [`Intent`]: the binary found on `PATH`, the conversation
//! selection, then the harness overlay (capture hook, config overrides, environment).
//! Execute that argv directly, without shell parsing. Run and save literal commands
//! verbatim; inspect their text only to select a display adapter ([`select`]).
//!
//! # Security invariant
//!
//! Use each ID from `parse_capture` or `live_session_id` as one argv element and as the
//! `resume` field in a session file. Return only IDs accepted by [`is_uuid`]; return `None`
//! for free text, paths, and malformed IDs. Use summary adapters only for display.

mod agy;
pub mod assets;
mod claude;
mod codex;
mod grok;
mod omp;
pub mod summary;

use std::{
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::SystemTime,
};

pub use agy::record_state;
pub use codex::record_arrival;

use crate::path;

/// Environment variable naming the capture file used by injected assets.
pub const CAPTURE_ENV: &str = "FLEETCOM_CAPTURE_FILE";

/// Environment variable carrying the configured `codex` notifier argv joined
/// by newlines. Instrumentation sets an empty value when no notifier is
/// configured so inherited values cannot reach the capture script.
pub const NOTIFY_CHAIN_ENV: &str = "FLEETCOM_NOTIFY_CHAIN";

/// Path to the daemon executable. Set this variable at launch to validate Codex
/// notifications with `--codex-notify-v1` and agy states with `--agy-state-v1`. Use the
/// same executable we used to install the asset. Without a usable path, skip both the
/// override and the injection.
pub const BINARY_ENV: &str = "FLEETCOM_BINARY";

/// Launch, capture, and resume behavior for one agent CLI.
pub trait Harness: Sync {
    /// Resolve the configuration root from the launch environment. For Codex, use it
    /// to read the notify route from `config.toml` and validate captures against
    /// rollouts. For Claude, read live registry records from `sessions/`. Return
    /// `None` if we don't need a configuration directory.
    fn resolve_home(&self, _env: &dyn Fn(&str) -> Option<PathBuf>) -> Option<PathBuf> {
        None
    }

    /// Program word and resume selector. Identify the tool by its word in the registry,
    /// launcher, and session files. Use the selector flag or subcommand before the
    /// conversation ID in [`intent_args`].
    fn shape(&self) -> (&'static str, &'static str);

    /// Flag for pinning a session ID at launch, if supported. With `None`, use the ID
    /// assigned by the tool and read it from capture or the registry.
    fn session_flag(&self) -> Option<&'static str> {
        None
    }

    /// Instrumentation for every launch of this tool: argv elements after the conversation
    /// selection, environment pairs, and a notice for reduced instrumentation. Resolve
    /// `home` from the launch environment; with `None`, use the platform-home fallback.
    /// Leave `resume_id` unset here and assign it from the intent in [`plan`].
    fn overlay(&self, capture: &CapturePaths, home: Option<&Path>) -> SpawnPlan;

    /// Extract a session ID from the capture file's contents. `pid` is the task's session
    /// leader: when other processes can write to the capture channel, use it to reject
    /// payloads written outside the task's own process. Return `None` by default for tools
    /// without an injected capture channel.
    fn parse_capture(&self, _payload: &str, _pid: Option<u32>) -> Option<String> {
        None
    }

    /// Whether the agent confirmed in `payload` that it opened an existing conversation.
    /// Validate `payload` for `pid` as in [`parse_capture`](Self::parse_capture).
    /// A confirmed conversation is resumable even before a turn in the current process.
    /// Default to `false` because we need evidence of a transcript in addition to an ID.
    fn opened_conversation(&self, _payload: &str, _pid: Option<u32>) -> bool {
        false
    }

    /// Validate `payload` against `pid` as in [`parse_capture`](Self::parse_capture).
    /// Return `true` only if we can confirm a missing transcript at the reported path.
    /// Default to `false`.
    fn transcript_missing(&self, _payload: &str, _pid: Option<u32>) -> bool {
        false
    }

    /// Check the exit `code` and final screen (`rows`) for a refusal to resume `id`.
    /// Default to `false` to keep the ID.
    fn refused_resume(&self, _id: &str, _code: i32, _rows: &[String]) -> bool {
        false
    }

    /// Read the current session ID from the tool's on-disk registry. `pid`,
    /// `cwd`, and `spawned` identify the task; implementations must reject a
    /// record that does not match all three. Defaults to `None`.
    fn live_session_id(
        &self,
        _pid: u32,
        _cwd: &Path,
        _spawned: SystemTime,
        _home: Option<&Path>,
    ) -> Option<String> {
        None
    }
}

/// Resolve a tool-specific override before the launch environment's home.
/// Without either, the consumer applies [`home_root`]'s platform fallback.
///
/// An empty value counts as unset, as in claude 2.1.358 and codex 0.180.0. Files
/// joined to an empty home would be looked up in the current directory, not in the
/// home in use by the agent.
fn env_home(
    env: &dyn Fn(&str) -> Option<PathBuf>,
    override_var: &str,
    dot_dir: &str,
) -> Option<PathBuf> {
    let set = |key| env(key).and_then(path::from_env_value);
    set(override_var).or_else(|| Some(set("HOME")?.join(dot_dir)))
}

/// Use the launch-time configuration root, falling back to this process's
/// platform home only when the launch supplied no root.
fn home_root(home: Option<&Path>, dot_dir: &str) -> Option<PathBuf> {
    home.map(Path::to_path_buf)
        .or_else(|| Some(dirs::home_dir()?.join(dot_dir)))
}

/// One registered agent CLI: capture harness and display adapter.
struct Agent {
    harness: &'static dyn Harness,
    summary: &'static dyn crate::preview::SummaryAdapter,
}

/// Registered CLIs, in launcher order.
static AGENTS: &[Agent] = &[
    Agent {
        harness: &claude::Claude,
        summary: &summary::ClaudeSummary,
    },
    Agent {
        harness: &codex::Codex,
        summary: &summary::CodexSummary,
    },
    Agent {
        harness: &grok::Grok,
        summary: &summary::GrokSummary,
    },
    Agent {
        harness: &omp::Omp,
        summary: &summary::OmpSummary,
    },
    Agent {
        harness: &agy::Agy,
        summary: &summary::AgySummary,
    },
];

/// Look up an agent by its exact registered `program` word. Do not match paths or
/// basenames.
fn agent(program: &str) -> Option<&'static Agent> {
    AGENTS.iter().find(|a| a.harness.shape().0 == program)
}

/// Look up the harness registered for an exact program word used by a managed
/// launch or session entry. Do not match paths or basenames.
pub fn registered(program: &str) -> Option<&'static dyn Harness> {
    agent(program).map(|a| a.harness)
}

/// List every registered program word in registry order. Subtract `installed` to identify
/// agents missing from the host.
pub fn program_words() -> impl Iterator<Item = &'static str> {
    AGENTS.iter().map(|a| a.harness.shape().0)
}

/// List registered program words found on `path`, in registry order, for the launcher menu.
/// Search for each word independently. Keep menu order independent of `path` order; return
/// an empty list for an empty `path`.
pub fn installed(path: &OsStr) -> Vec<&'static str> {
    program_words()
        .filter(|program| find_on_path(program, path).is_some())
        .collect()
}

/// Find the first executable regular file named `program` in `path`. Preserve the path as
/// found: after a self-update of `~/.local/bin/claude`, follow the new symlink target on
/// the next launch. Skip relative components (empty, `.`, `bin`): resolving them against
/// the daemon's cwd during lookup and the task's cwd at exec could select different files.
pub fn find_on_path(program: &str, path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(program))
        .find(|candidate| executable_file(candidate))
}

/// Whether `path` is a regular file with any execute bit, following symlinks.
fn executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Identity of the executable at the end of a binary's symlink chain.
///
/// Canonicalize the path because agents can install executables in versioned directories
/// and link to them from `PATH`. Claude can rewrite its symlink with the same target,
/// so use the target's metadata. Compare the entire identity to catch replacements at
/// the same path. An installer can change the inode, mtime, or length there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryIdentity {
    path: PathBuf,
    dev: u64,
    ino: u64,
    mtime: i64,
    mtime_nsec: i64,
    len: u64,
}

impl BinaryIdentity {
    /// Resolve `path` through every symlink and stat the final file. Return `None` on any
    /// I/O error, including a missing file or a dangling link.
    pub fn of(path: &Path) -> Option<Self> {
        let path = fs::canonicalize(path).ok()?;
        let m = fs::metadata(&path).ok()?;
        Some(Self {
            dev: m.dev(),
            ino: m.ino(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
            len: m.len(),
            path,
        })
    }
}

/// Select a display-only summary adapter by the basename of the command's first
/// whitespace-separated word. Arguments and a space-separated compound (`claude && vim`)
/// still select; an environment prefix or shell syntax glued to the word (`claude;`) does
/// not. Apply this selection to literal and managed tasks without enabling harness reads
/// for literal tasks.
pub fn select(command: &str) -> Option<&'static dyn crate::preview::SummaryAdapter> {
    let first = command.split_whitespace().next()?;
    let name = Path::new(first).file_name()?.to_str()?;
    agent(name).map(|a| a.summary)
}

/// Conversation selection for a managed launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intent {
    /// Start a new conversation. When a [`Harness::session_flag`] is available, mint an ID
    /// in the supervisor.
    Fresh,
    /// Resume the conversation with this ID, validated by [`is_uuid`] at its source:
    /// capture, a registry record, or a session file.
    Resume(String),
}

/// Build conversation-selection argv and report the target ID when known. For `Fresh`, pin
/// `fresh_id` through the tool's session flag, if supported. With `None` (a mint failure),
/// launch unpinned, as in prior releases. For `Resume`, place the ID after the resume
/// selector. Pass the ID as one argv element without shell parsing; also validate it with
/// [`is_uuid`].
pub fn intent_args(
    h: &dyn Harness,
    intent: &Intent,
    fresh_id: Option<&str>,
) -> (Vec<OsString>, Option<String>) {
    match intent {
        Intent::Fresh => match (h.session_flag(), fresh_id) {
            (Some(flag), Some(id)) => (vec![flag.into(), id.into()], Some(id.to_string())),
            _ => (Vec::new(), None),
        },
        Intent::Resume(id) => {
            debug_assert!(is_uuid(id), "Intent::Resume carries a validated ID");
            (
                vec![h.shape().1.into(), id.as_str().into()],
                Some(id.clone()),
            )
        }
    }
}

/// Build the complete launch plan for `h`: conversation selection first, then the overlay.
/// Use this order for every tool because each accepts its subcommand or session flag before
/// config flags (`codex resume <id> -c …`).
pub fn plan(
    h: &dyn Harness,
    intent: &Intent,
    fresh_id: Option<&str>,
    capture: &CapturePaths,
    home: Option<&Path>,
) -> SpawnPlan {
    let (mut args, resume_id) = intent_args(h, intent, fresh_id);
    let overlay = h.overlay(capture, home);
    args.extend(overlay.args);
    SpawnPlan {
        args,
        resume_id,
        ..overlay
    }
}

/// Capture paths allocated by [`assets::CaptureAssets::paths_for`].
#[derive(Debug, Clone)]
pub struct CapturePaths {
    /// Per-run path available to an injected capture asset.
    pub capture_file: PathBuf,
    /// Additive settings file passed to `claude --settings`.
    pub claude_settings: PathBuf,
    /// Program installed through `codex`'s `notify` config override.
    pub codex_notify: PathBuf,
    /// Extension module loaded by `omp -e`, which appends to the user's own
    /// extensions rather than replacing them.
    pub omp_capture: PathBuf,
    /// Settings file for `agy --settings`. Override `title` for one session.
    pub agy_settings: PathBuf,
    /// Store the executable path returned by the allocation-time probe; use
    /// `None` when it finds no usable executable.
    pub fleetcom_binary: Option<PathBuf>,
}

impl CapturePaths {
    /// The capture-file pair every capturing overlay exports.
    pub fn capture_env(&self) -> (OsString, OsString) {
        (
            CAPTURE_ENV.into(),
            self.capture_file.clone().into_os_string(),
        )
    }
}

/// Spawn-time additions for one managed launch: argv elements passed to the
/// binary directly, never shell text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnPlan {
    /// Argv elements after the binary.
    pub args: Vec<OsString>,
    /// Environment pairs added to the child.
    pub env: Vec<(OsString, OsString)>,
    /// Session ID known at launch: the pinned fresh ID or the resumed ID.
    pub resume_id: Option<String>,
    /// One-line explanation of reduced instrumentation, shown on the status line after a
    /// successful spawn interactively, or folded into a load's summary line.
    pub notice: Option<String>,
}

/// Validate a session ID at the argv and session-file boundary: exactly
/// `8-4-4-4-12` lowercase hex.
pub fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, &c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => matches!(c, b'0'..=b'9' | b'a'..=b'f'),
        })
}

/// Read a validated session ID at `key` in a capture payload or Codex rollout header.
/// Validate with [`is_uuid`].
fn capture_id(v: &jzon::JsonValue, key: &str) -> Option<String> {
    let id = v[key].as_str()?;
    is_uuid(id).then(|| id.to_string())
}

/// Write `contents` to `<capture>.<pid>.tmp` beside the capture file, then rename it over
/// the destination so readers never see a partial write. On either error, try to remove
/// the temporary file.
fn replace_slot(capture: &Path, contents: &str) -> io::Result<()> {
    let mut tmp = capture.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let result = fs::write(&tmp, contents).and_then(|()| fs::rename(&tmp, capture));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Generate a v4 UUID from `/dev/urandom`. Return `None` on a read failure; launch
/// without pinning an ID in that case.
pub fn uuid_v4() -> Option<String> {
    use std::fmt::Write;
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")
        .ok()?
        .read_exact(&mut bytes)
        .ok()?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut out = String::with_capacity(36);
    for (i, b) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        let _ = write!(out, "{b:02x}");
    }
    Some(out)
}

/// Fixtures for harness launch and capture tests.
#[cfg(test)]
pub mod fixtures {
    use std::{ffi::OsString, path::PathBuf};

    use super::CapturePaths;

    /// Strict v4 UUID used wherever a valid session ID is needed.
    pub const ID: &str = "c8c4a5cc-0b32-4ba0-a6b4-6ed08c218e0d";
    /// A second distinct ID for precedence cases.
    pub const OTHER: &str = "11111111-2222-4333-8444-555555555555";

    /// Thread IDs reported through one codex process's notifier: the conversation on
    /// screen, a sub-agent it spawned, and the hidden title thread. Codex thread IDs are
    /// v7; use these so fixtures match real rollouts (`is_uuid` checks no version field).
    pub const CODEX_ROOT: &str = "019f5453-de22-7240-b2e5-0d32692aa6d9";
    pub const CODEX_CHILD: &str = "019f5454-0c11-7b33-9a4e-5f0e6d7c8b9a";
    pub const CODEX_TITLE: &str = "019f5453-de9f-7e61-8c0d-1a2b3c4d5e6f";

    /// Argv elements from string literals, for snapshot assertions.
    pub(super) fn argv(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    /// Capture-path fixture. Include spaces in asset paths to test TOML quoting.
    pub(super) fn paths() -> CapturePaths {
        CapturePaths {
            capture_file: PathBuf::from("/tmp/cap/session.json"),
            claude_settings: PathBuf::from("/tmp/Application Support/fleetcom.json"),
            codex_notify: PathBuf::from("/tmp/Application Support/notify.sh"),
            omp_capture: PathBuf::from("/tmp/Application Support/omp-capture.js"),
            agy_settings: PathBuf::from("/tmp/Application Support/agy-settings.json"),
            fleetcom_binary: Some(PathBuf::from("/tmp/Application Support/fleetcom")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        fixtures::{ID, OTHER},
        *,
    };

    /// Path prefix used to verify that registration never matches by basename.
    const BIN: &str = "/usr/local/bin";

    #[test]
    fn is_uuid_accepts_only_the_strict_shape() {
        assert!(is_uuid(ID));
        assert!(is_uuid("00000000-0000-0000-0000-000000000000"));

        // Uppercase, length, dash placement, non-hex, and free text fail.
        assert!(!is_uuid("C8C4A5CC-0B32-4BA0-A6B4-6ED08C218E0D"));
        assert!(!is_uuid("c8c4a5cc-0b32-4ba0-a6b4-6ed08c218e0"));
        assert!(!is_uuid("c8c4a5cc-0b32-4ba0-a6b4-6ed08c218e0dd"));
        assert!(!is_uuid("c8c4a5cc0b32-4ba0-a6b4-6ed08c218e0d0"));
        assert!(!is_uuid("c8c4a5cc-0b32-4ba0-a6b4-6ed08c218g0d"));
        assert!(!is_uuid("my session name"));
        assert!(!is_uuid("/tmp/evil; rm -rf ~"));
        assert!(!is_uuid(""));
    }

    /// Override first, then the dot directory under `HOME`, then `None` for
    /// [`home_root`]'s platform fallback. An empty value at either step falls
    /// through to the next one.
    #[test]
    fn resolve_home_treats_empty_variables_as_unset() {
        let cases: [(&dyn Harness, &str, &str); 2] = [
            (&claude::Claude, "CLAUDE_CONFIG_DIR", ".claude"),
            (&codex::Codex, "CODEX_HOME", ".codex"),
        ];
        for (harness, var, dot_dir) in cases {
            let resolve = |override_dir: Option<&str>, home: Option<&str>| {
                harness.resolve_home(&|key| match key {
                    "HOME" => home.map(PathBuf::from),
                    k if k == var => override_dir.map(PathBuf::from),
                    _ => None,
                })
            };
            let under_home = Some(Path::new("/home/u").join(dot_dir));

            assert_eq!(resolve(None, Some("/home/u")), under_home, "{var}");
            assert_eq!(resolve(Some(""), Some("/home/u")), under_home, "{var}");
            for unset in [None, Some("")] {
                assert_eq!(resolve(unset, Some("")), None, "{var}={unset:?}");
                assert_eq!(resolve(unset, None), None, "{var}={unset:?}");
            }
            // Keep any other value verbatim, relative paths and whitespace included.
            for kept in ["/cfg", "rel", " "] {
                assert_eq!(
                    resolve(Some(kept), Some("")),
                    Some(PathBuf::from(kept)),
                    "{var}"
                );
            }
        }
    }

    #[test]
    fn uuid_v4_is_strict_versioned_and_random() {
        let a = uuid_v4().expect("/dev/urandom must be readable");
        let b = uuid_v4().unwrap();
        assert!(is_uuid(&a));
        assert_eq!(a.as_bytes()[14], b'4', "version nibble");
        assert!(
            matches!(a.as_bytes()[19], b'8' | b'9' | b'a' | b'b'),
            "variant bits"
        );
        assert_ne!(a, b);
    }

    /// Pin an ID only when a session flag is supported. On resume, place the ID after the
    /// tool's selector. Report the ID selected by the intent.
    #[test]
    fn intent_args_pin_only_behind_a_session_flag_and_always_resume() {
        for a in AGENTS {
            let h = a.harness;
            let (prog, sel) = h.shape();
            let expected = match h.session_flag() {
                Some(flag) => (vec![OsString::from(flag), ID.into()], Some(ID.to_string())),
                None => (Vec::new(), None),
            };
            assert_eq!(intent_args(h, &Intent::Fresh, Some(ID)), expected, "{prog}");
            assert_eq!(
                intent_args(h, &Intent::Fresh, None),
                (Vec::new(), None),
                "{prog}: a mint failure launches unpinned"
            );
            assert_eq!(
                intent_args(h, &Intent::Resume(OTHER.into()), Some(ID)),
                (
                    vec![OsString::from(sel), OTHER.into()],
                    Some(OTHER.to_string())
                ),
                "{prog}: a resume ignores the minted id"
            );
        }
    }

    /// Only the exact program word is a registered agent: no paths, no
    /// prefixes, no basename matching.
    #[test]
    fn registered_matches_the_exact_program_word() {
        for a in AGENTS {
            let prog = a.harness.shape().0;
            assert_eq!(registered(prog).map(|h| h.shape().0), Some(prog));
            assert!(registered(&format!("{BIN}/{prog}")).is_none(), "{prog}");
            assert!(registered(&format!("{prog}x")).is_none(), "{prog}");
        }
        assert!(registered("vim").is_none());
        assert!(registered("").is_none());
    }

    /// Search absolute PATH components only. Skip directories and files without an execute
    /// bit; stop at the first match. Preserve symlinks as found without canonicalizing the
    /// target.
    #[test]
    fn find_on_path_takes_the_first_executable_file_in_an_absolute_dir() {
        use crate::testutil::{temp, write_executable};
        use std::{os::unix::fs::symlink, path::Component};
        let dir = temp("find_on_path");
        let (a, b, c, l) = (dir.join("a"), dir.join("b"), dir.join("c"), dir.join("l"));
        for d in [&a, &b, &c] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(a.join("claude"), "#!/bin/sh\n").unwrap(); // no execute bit
        fs::create_dir_all(a.join("codex")).unwrap(); // a directory
        write_executable(&b.join("claude"), "");
        write_executable(&c.join("claude"), "");
        write_executable(&c.join("grok"), "");
        symlink(&c, &l).unwrap();
        let join = |dirs: &[&Path]| std::env::join_paths(dirs).unwrap();

        assert_eq!(
            find_on_path("claude", &join(&[&a, &b, &c])),
            Some(b.join("claude")),
            "the first executable regular file wins"
        );
        assert_eq!(find_on_path("codex", &join(&[&a, &b, &c])), None);
        assert_eq!(find_on_path("omp", &join(&[&a, &b, &c])), None);
        assert_eq!(
            find_on_path("grok", &join(&[&l, &c])),
            Some(l.join("grok")),
            "a link is returned as found, never canonicalized"
        );
        assert_eq!(find_on_path("claude", OsStr::new("")), None);

        // Skip this relative spelling of `b` even though it is reachable from this
        // process's cwd: at exec, it would be resolved against the task's cwd.
        let cwd = std::env::current_dir().unwrap();
        let ups = cwd
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .count();
        let rel: PathBuf = std::iter::repeat_n("..", ups)
            .collect::<PathBuf>()
            .join(b.strip_prefix("/").unwrap());
        assert!(
            executable_file(&rel.join("claude")),
            "premise: the relative spelling reaches the binary from here"
        );
        let mut relative = vec![PathBuf::new(), ".".into(), "bin".into(), rel];
        assert_eq!(
            find_on_path("claude", &std::env::join_paths(&relative).unwrap()),
            None
        );
        relative.push(b.clone());
        assert_eq!(
            find_on_path("claude", &std::env::join_paths(&relative).unwrap()),
            Some(b.join("claude")),
            "the absolute component behind them still resolves"
        );
    }

    /// Distinguish the file reached through a symlink chain after retargeting a link,
    /// renaming over the target, or rewriting it in place. Return no identity for a
    /// missing file or dangling link.
    #[test]
    fn binary_identity_tracks_the_resolved_file() {
        use crate::testutil::{temp, write_executable};
        use std::os::unix::fs::symlink;
        let dir = temp("binary_identity");
        let (v1, v2) = (dir.join("v1"), dir.join("v2"));
        write_executable(&v1, "echo one");
        write_executable(&v2, "echo two");
        let id = |p: &Path| BinaryIdentity::of(p).expect("an existing file has an identity");

        assert_eq!(id(&v1), id(&v1), "the same file");
        assert_ne!(id(&v1), id(&v2), "a different file");

        // Two links deep, as codex's `bin/codex` → `current/…` → `releases/<v>/…`.
        let (link, outer) = (dir.join("link"), dir.join("outer"));
        symlink(&v1, &link).unwrap();
        symlink(&link, &outer).unwrap();
        assert_eq!(id(&outer), id(&v1), "a chain resolves to its final file");

        // Retarget the inner link by renaming a replacement over it.
        let staged = dir.join("staged");
        symlink(&v2, &staged).unwrap();
        fs::rename(&staged, &link).unwrap();
        assert_eq!(id(&outer), id(&v2), "a retargeted link");

        // Rename a new file over the target to change the inode at the same path.
        let before = id(&v2);
        let fresh = dir.join("fresh");
        write_executable(&fresh, "echo two");
        fs::rename(&fresh, &v2).unwrap();
        assert_ne!(id(&v2), before, "a file renamed over the target");

        // Rewrite in place to change the length at the same path and inode.
        let before = id(&v2);
        write_executable(&v2, "echo two, rewritten");
        assert_ne!(id(&v2), before, "the same path rewritten");

        assert_eq!(BinaryIdentity::of(&dir.join("missing")), None);
        fs::remove_file(&v2).unwrap();
        assert_eq!(BinaryIdentity::of(&outer), None, "a dangling chain");
    }

    /// List only registered words, in registry order, regardless of `PATH` order. Return an
    /// empty menu for an empty `PATH`.
    #[test]
    fn installed_follows_registry_order_not_path_order() {
        use crate::testutil::{temp, write_executable};
        let dir = temp("installed");
        let (a, b) = (dir.join("a"), dir.join("b"));
        for d in [&a, &b] {
            fs::create_dir_all(d).unwrap();
        }
        for name in ["agy", "omp", "grok", "vim"] {
            write_executable(&a.join(name), "");
        }
        write_executable(&b.join("claude"), "");
        let join = |dirs: &[&Path]| std::env::join_paths(dirs).unwrap();

        assert_eq!(
            installed(&join(&[&a, &b])),
            ["claude", "grok", "omp", "agy"]
        );
        assert_eq!(installed(&join(&[&b])), ["claude"]);
        assert_eq!(installed(OsStr::new("")), Vec::<&str>::new());
    }
}
