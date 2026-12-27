//! For managed launches, capture the conversation ID that the Antigravity CLI (`agy`)
//! assigns: no flag pins one on a fresh launch. Launch with `--no-server`, and layer a
//! `title` command over the user's settings through `--settings`. agy runs that command on
//! each state change with the session state as JSON on stdin.
//!
//! Pass each state to `fleetcom --agy-state-v1` ([`record_state`]). Replace the capture file
//! with the PID of the agy process and the conversation ID, and with nothing else: the
//! account email, quota, and working directory are in the same JSON. Write nothing for a
//! state without a valid ID, to preserve an accepted one: `conversation_id` is `""` before
//! the first prompt and briefly during a switch in agy's Agent View.

use std::{
    io::Read,
    path::{Path, PathBuf},
};

use super::{
    BINARY_ENV, CAPTURE_ENV, CapturePaths, Harness, SpawnPlan, capture_id, is_uuid, replace_slot,
};
use crate::task::positive_pid;

/// Keep the conversation in the task's process, under `fleetcom` supervision. Without this
/// flag, a user setting (`sharedServer` or `agentViewOnStart`) can attach the launch to
/// agy's shared background server, where turns outlive the task.
const EMBEDDED_FLAG: &str = "--no-server";

/// Upper bound on the state JSON read from stdin. A state is one small object; refuse
/// anything past 1 MiB instead of buffering an unbounded stream.
const STATE_MAX: u64 = 1024 * 1024;

/// Status-line prefix for a launch with only [`EMBEDDED_FLAG`].
const CAPTURE_OFF: &str = "agy capture unavailable";

pub struct Agy;

impl Harness for Agy {
    fn shape(&self) -> (&'static str, &'static str) {
        ("agy", "--resume")
    }

    /// Include [`EMBEDDED_FLAG`] on every launch. Append the settings overlay and set the
    /// environment for its command only when this binary is usable; otherwise, include a
    /// notice explaining why capture is disabled. Omit the session flag: you cannot pin an
    /// agy ID at launch.
    fn overlay(&self, capture: &CapturePaths, _home: Option<&Path>) -> SpawnPlan {
        let mut plan = SpawnPlan {
            args: vec![EMBEDDED_FLAG.into()],
            ..SpawnPlan::default()
        };
        // Only this binary writes the slot. Without a usable path, leave the user's own
        // `title` setting in place: no ID could be captured in exchange for it.
        let Some(binary) = &capture.fleetcom_binary else {
            plan.notice = Some(format!(
                "{CAPTURE_OFF}: fleetcom binary replaced; restart the daemon"
            ));
            return plan;
        };
        plan.args.extend([
            "--settings".into(),
            capture.agy_settings.clone().into_os_string(),
        ]);
        plan.env = vec![
            capture.capture_env(),
            (BINARY_ENV.into(), binary.clone().into_os_string()),
        ];
        plan
    }

    /// Accept exactly `<pid>\n<uuid>`: the v1 format written by [`record_state`]. Require
    /// the decimal `pid` of the task leader on the first line. agy is executed directly, so
    /// the leader is the agy process that ran the title command. Do not trim whitespace; no
    /// trailing newline is written in that format. Without a task PID, ownership cannot be
    /// checked.
    fn parse_capture(&self, payload: &str, pid: Option<u32>) -> Option<String> {
        let id = payload.strip_prefix(&format!("{}\n", pid?))?;
        is_uuid(id).then(|| id.to_string())
    }

    /// Accept any valid capture because every ID agy reports is resumable: one that was
    /// never prompted (after `/new`), and one whose process was terminated mid-turn.
    fn opened_conversation(&self, payload: &str, pid: Option<u32>) -> bool {
        self.parse_capture(payload, pid).is_some()
    }
}

/// Validate one session state through `--agy-state-v1` and replace the capture file with
/// `<pid>\n<uuid>`. `pid` is the title command's `$PPID`: the agy process that ran it. Read
/// the state JSON from `state` and the slot's path from [`CAPTURE_ENV`] in `env`.
///
/// Return the ID written. Return `None` without writing if no capture path is set, `pid` is
/// not a positive decimal, `state` is longer than [`STATE_MAX`] or is not JSON,
/// `conversation_id` is not a strict UUID, or the write fails.
pub fn record_state(
    pid: &str,
    state: impl Read,
    env: &dyn Fn(&str) -> Option<PathBuf>,
) -> Option<String> {
    let capture = env(CAPTURE_ENV).filter(|p| !p.as_os_str().is_empty())?;
    let pid = positive_pid(pid)?;
    let id = capture_id(&jzon::parse(&read_state(state)?).ok()?, "conversation_id")?;
    replace_slot(&capture, &format!("{pid}\n{id}")).ok()?;
    Some(id)
}

/// Read all of `state`. Return `None` past [`STATE_MAX`] bytes, on a read error, or for
/// text that is not UTF-8. Read one byte past the bound to tell a full-length state from a
/// longer one: a truncated read is not proof of an invalid state.
fn read_state(state: impl Read) -> Option<String> {
    let mut text = Vec::new();
    let read = state.take(STATE_MAX + 1).read_to_end(&mut text).ok()?;
    if read as u64 > STATE_MAX {
        return None;
    }
    String::from_utf8(text).ok()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::{
        harness::{
            Intent,
            fixtures::{ID, OTHER, argv, paths},
            plan,
        },
        testutil::{agy_state, temp},
    };

    /// The overlay path from [`paths`].
    const SETTINGS: &str = "/tmp/Application Support/agy-settings.json";

    /// Task leader PID used by the capture-gate cases.
    const OWNER: u32 = 4242;

    /// Parse `payload` as the capture file of a task led by [`OWNER`].
    fn parse_owned(payload: &str) -> Option<String> {
        Agy.parse_capture(payload, Some(OWNER))
    }

    /// Record `state` from the process `pid` into the slot at `cap`.
    fn record(cap: &Path, pid: &str, state: &str) -> Option<String> {
        record_state(pid, state.as_bytes(), &|key| {
            (key == CAPTURE_ENV).then(|| cap.to_path_buf())
        })
    }

    /// Names in `dir`, sorted.
    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// For fresh launches, include only the overlay and ignore the minted ID: pinning is
    /// unsupported. For resumes, specify the conversation first. Set the capture file and
    /// the validation binary in the environment in both cases.
    #[test]
    fn managed_argv_embeds_the_conversation_and_layers_settings() {
        let fresh = plan(&Agy, &Intent::Fresh, Some(ID), &paths(), None);
        assert_eq!(fresh.args, argv(&["--no-server", "--settings", SETTINGS]));
        assert_eq!(fresh.resume_id, None, "the minted id is ignored");
        assert_eq!(fresh.notice, None);
        assert_eq!(
            fresh.env,
            vec![
                paths().capture_env(),
                (
                    BINARY_ENV.into(),
                    paths().fleetcom_binary.unwrap().into_os_string()
                ),
            ]
        );

        let resume = plan(&Agy, &Intent::Resume(OTHER.into()), None, &paths(), None);
        assert_eq!(
            resume.args,
            argv(&["--resume", OTHER, "--no-server", "--settings", SETTINGS])
        );
        assert_eq!(resume.resume_id.as_deref(), Some(OTHER));
        assert_eq!(resume.env, fresh.env);
        assert_eq!(resume.notice, None);
    }

    /// Without a usable binary, include only the embedded flag and a notice. On managed
    /// resumes, preserve the conversation selection before the reduced overlay.
    #[test]
    fn overlay_without_a_usable_binary_keeps_only_the_embedded_flag() {
        let paths = CapturePaths {
            fleetcom_binary: None,
            ..paths()
        };
        let notice = "agy capture unavailable: fleetcom binary replaced; restart the daemon";
        for (intent, args) in [
            (Intent::Fresh, argv(&["--no-server"])),
            (
                Intent::Resume(ID.into()),
                argv(&["--resume", ID, "--no-server"]),
            ),
        ] {
            let plan = plan(&Agy, &intent, None, &paths, None);
            assert_eq!(plan.args, args, "{intent:?}");
            assert!(plan.env.is_empty(), "{intent:?}: no command, no env");
            assert_eq!(plan.notice.as_deref(), Some(notice), "{intent:?}");
        }
    }

    /// Write exactly the PID and the ID. Replace the entire previous slot, including any
    /// excess bytes, and leave no temporary file. Keep every other field of the state out
    /// of the namespace.
    #[test]
    fn record_state_writes_only_the_pid_and_the_id() {
        let slot = temp("agy_state_write");
        let cap = slot.join("task-1-0.json");
        fs::write(&cap, "9".repeat(4096)).unwrap();
        let state = agy_state(ID);
        assert!(state.contains("someone@example.com"), "premise: {state}");

        assert_eq!(record(&cap, "4242", &state).as_deref(), Some(ID));
        let written = fs::read_to_string(&cap).unwrap();
        assert_eq!(written, format!("4242\n{ID}"));
        assert_eq!(parse_owned(&written).as_deref(), Some(ID));
        assert_eq!(names(&slot), ["task-1-0.json"]);

        // A switched conversation replaces the accepted one.
        assert_eq!(
            record(&cap, "4242", &agy_state(OTHER)).as_deref(),
            Some(OTHER)
        );
        assert_eq!(fs::read_to_string(&cap).unwrap(), format!("4242\n{OTHER}"));
    }

    /// Refuse before touching the slot: create none, and leave an accepted one unchanged.
    /// An empty ID is routine, before the first prompt and during an Agent View switch.
    #[test]
    fn record_state_refuses_without_writing() {
        let slot = temp("agy_state_refuse");
        let (missing, cap) = (slot.join("task-1-0.json"), slot.join("task-2-0.json"));
        let accepted = format!("4242\n{OTHER}");
        fs::write(&cap, &accepted).unwrap();
        for state in [
            agy_state(""),
            agy_state("my session"),
            agy_state("../../x"),
            agy_state(&ID.to_uppercase()),
            agy_state(&ID[..35]),
            agy_state(&format!("{ID}\\n")),
            // The same value under the sibling key is not a fallback.
            format!(r#"{{"session_id":"{ID}"}}"#),
            format!(r#"{{"conversation_id":["{ID}"]}}"#),
            r#"{"conversation_id":7}"#.to_string(),
            r#"{"conversation_id":null}"#.to_string(),
            "{}".to_string(),
            format!(r#""{ID}""#),
            ID.to_string(),
            "not json".to_string(),
            agy_state(ID)[..60].to_string(),
            String::new(),
        ] {
            assert_eq!(record(&missing, "4242", &state), None, "{state:?}");
            assert_eq!(record(&cap, "4242", &state), None, "{state:?}");
            assert_eq!(fs::read_to_string(&cap).unwrap(), accepted, "{state:?}");
        }
        let mut invalid = agy_state(ID).into_bytes();
        let at = invalid.iter().position(|b| *b == b'@').unwrap();
        invalid[at] = 0xff;
        let env = |key: &str| (key == CAPTURE_ENV).then(|| cap.clone());
        assert_eq!(record_state("4242", &invalid[..], &env), None, "not UTF-8");
        assert_eq!(fs::read_to_string(&cap).unwrap(), accepted);
        assert_eq!(names(&slot), ["task-2-0.json"], "no slot or temporary file");
    }

    /// Require a positive decimal PID even with a valid state. No task leader matches any
    /// other stamp, so an accepted ID would be lost for nothing.
    #[test]
    fn record_state_requires_a_positive_decimal_pid() {
        let slot = temp("agy_state_pid");
        let cap = slot.join("task-1-0.json");
        let accepted = format!("4242\n{OTHER}");
        fs::write(&cap, &accepted).unwrap();
        for pid in [
            "",
            "0",
            "-1",
            "+4242",
            " 4242",
            "4242 ",
            "4242\n",
            "0x1092",
            "4242.0",
            "$PPID",
            "99999999999",
        ] {
            assert_eq!(record(&cap, pid, &agy_state(ID)), None, "{pid:?}");
            assert_eq!(fs::read_to_string(&cap).unwrap(), accepted, "{pid:?}");
        }
        assert_eq!(names(&slot), ["task-1-0.json"]);
    }

    /// Accept a state of exactly [`STATE_MAX`] bytes. Refuse one byte more, padded with
    /// trailing whitespace so that the state is still valid JSON at any cut past the
    /// object.
    #[test]
    fn record_state_bounds_the_state() {
        let slot = temp("agy_state_bound");
        let cap = slot.join("task-1-0.json");
        let accepted = format!("4242\n{OTHER}");
        fs::write(&cap, &accepted).unwrap();
        let max = usize::try_from(STATE_MAX).unwrap();
        let mut state = agy_state(ID);
        state.push_str(&" ".repeat(max + 1 - state.len()));

        assert_eq!(state.len(), max + 1);
        assert_eq!(record(&cap, "4242", &state), None);
        assert_eq!(fs::read_to_string(&cap).unwrap(), accepted);

        assert_eq!(record(&cap, "4242", &state[..max]).as_deref(), Some(ID));
        assert_eq!(fs::read_to_string(&cap).unwrap(), format!("4242\n{ID}"));
    }

    /// Without a capture path, write nothing even for a valid state; treat an empty path as
    /// unset. Refuse a write when the slot's directory is gone, as after dropping the
    /// daemon's namespace.
    #[test]
    fn record_state_needs_a_writable_slot() {
        for capture in [None, Some(PathBuf::new())] {
            let env = |key: &str| capture.clone().filter(|_| key == CAPTURE_ENV);
            assert_eq!(
                record_state("4242", agy_state(ID).as_bytes(), &env),
                None,
                "{capture:?}"
            );
        }
        let slot = temp("agy_state_badslot");
        let cap = slot.join("missing").join("task-1-0.json");
        assert_eq!(record(&cap, "4242", &agy_state(ID)), None);
        assert_eq!(names(&slot), Vec::<String>::new());
    }

    /// Accept only the leader's exact stamp. Reject other PIDs, including those that share a
    /// decimal prefix or suffix, and every capture when the task has no PID.
    #[test]
    fn parse_capture_refuses_a_foreign_stamp() {
        let owned = format!("{OWNER}\n{ID}");
        assert_eq!(parse_owned(&owned).as_deref(), Some(ID));
        for foreign in [1, 424, 242, 4243, 42420, 14242] {
            assert_eq!(parse_owned(&format!("{foreign}\n{ID}")), None, "{foreign}");
            assert_eq!(Agy.parse_capture(&owned, Some(foreign)), None, "{foreign}");
        }
        assert_eq!(Agy.parse_capture(&owned, None), None, "no pid");
        for stamp in [
            "", "pid", "+4242", "-4242", "04242", " 4242", "4242 ", "4242\r",
        ] {
            assert_eq!(parse_owned(&format!("{stamp}\n{ID}")), None, "{stamp:?}");
        }
    }

    /// Require a strict UUID and nothing else after a valid stamp: the ID becomes a resume
    /// argv element and a session-file field. Refuse every torn prefix of a complete slot.
    #[test]
    fn parse_capture_returns_only_strict_ids_under_a_valid_stamp() {
        for rest in [
            format!("{ID}\n"),
            format!("{ID} "),
            format!(" {ID}"),
            format!("\n{ID}"),
            format!("{ID}\n{OTHER}"),
            ID.to_uppercase(),
            "my session".to_string(),
            agy_state(ID),
        ] {
            assert_eq!(parse_owned(&format!("{OWNER}\n{rest}")), None, "{rest:?}");
        }
        assert_eq!(parse_owned(ID), None, "no stamp");
        let complete = format!("{OWNER}\n{ID}");
        for cut in 0..complete.len() {
            assert_eq!(
                parse_owned(&complete[..cut]),
                None,
                "{:?}",
                &complete[..cut]
            );
        }
    }

    /// Any accepted capture is an open conversation; a refused one is not.
    #[test]
    fn opened_conversation_follows_parse_capture() {
        let owned = format!("{OWNER}\n{ID}");
        assert!(Agy.opened_conversation(&owned, Some(OWNER)));
        assert!(!Agy.opened_conversation(&owned, Some(424)), "foreign");
        assert!(!Agy.opened_conversation(&owned, None), "no pid");
        assert!(!Agy.opened_conversation(&format!("{OWNER}\n"), Some(OWNER)));
        assert!(!Agy.opened_conversation("", Some(OWNER)));
    }
}
