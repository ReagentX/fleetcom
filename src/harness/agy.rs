//! Capture the conversation ID for a managed Antigravity CLI (`agy`) task. We cannot pin
//! an ID on a fresh launch. Instead, pass `--no-server` and use `--settings` to override
//! `title` for this session. On each state change, read the session JSON from the title
//! command's stdin.
//!
//! In `fleetcom --agy-state-v1` ([`record_state`]), write only the agy PID and
//! conversation ID. Discard the other fields, including the account email, quota, and
//! working directory. If we receive no valid ID, keep the previous capture. We see
//! `"conversation_id":""` before the first prompt and briefly during an Agent View switch.

use std::{
    io::Read,
    path::{Path, PathBuf},
};

use super::{
    BINARY_ENV, CAPTURE_ENV, CapturePaths, Harness, SpawnPlan, capture_id, is_uuid, replace_slot,
};
use crate::{path, task::positive_pid};

/// Keep the conversation in the task's process. With `sharedServer` or `agentViewOnStart`
/// enabled, we could otherwise connect to a shared server and leave a turn running after
/// killing the task.
const EMBEDDED_FLAG: &str = "--no-server";

/// Limit the session JSON to 1 MiB to bound how much we buffer from stdin.
const STATE_MAX: u64 = 1024 * 1024;

/// Status-line prefix for a launch with only [`EMBEDDED_FLAG`].
const CAPTURE_OFF: &str = "agy capture unavailable";

pub struct Agy;

impl Harness for Agy {
    fn shape(&self) -> (&'static str, &'static str) {
        ("agy", "--resume")
    }

    /// Always pass [`EMBEDDED_FLAG`]. With a usable fleetcom executable, add the settings
    /// overlay and the environment variables for the title command. Otherwise, report why
    /// we skipped capture. Omit the session flag because we cannot pin an agy ID.
    fn overlay(&self, capture: &CapturePaths, _home: Option<&Path>) -> SpawnPlan {
        let mut plan = SpawnPlan {
            args: vec![EMBEDDED_FLAG.into()],
            ..SpawnPlan::default()
        };
        // Without a way to record the ID, leave the user's `title` command in place.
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

    /// Accept exactly `<pid>\n<uuid>`, the v1 format from [`record_state`]. Check the
    /// first line against the task leader's decimal PID. Since we execute agy directly,
    /// we expect the same PID as the title command's `$PPID`. Reject captures without a
    /// known leader PID or with any extra whitespace, including a trailing newline.
    fn parse_capture(&self, payload: &str, pid: Option<u32>) -> Option<String> {
        let id = payload.strip_prefix(&format!("{}\n", pid?))?;
        is_uuid(id).then(|| id.to_string())
    }

    /// Treat every valid capture as resumable. We can resume even before the first prompt
    /// after `/new` or after terminating agy mid-turn.
    fn opened_conversation(&self, payload: &str, pid: Option<u32>) -> bool {
        self.parse_capture(payload, pid).is_some()
    }
}

/// Validate one session state for `--agy-state-v1`. Read JSON from `state` and the
/// capture path from [`CAPTURE_ENV`] in `env`. For `pid`, pass the title command's
/// `$PPID` to identify the agy process.
///
/// Replace the capture file with `<pid>\n<uuid>` and return the conversation ID. Require
/// a positive decimal PID, at most [`STATE_MAX`] bytes of UTF-8 JSON, and a strict UUID
/// in `conversation_id`. Return `None` and leave the previous capture intact on a missing
/// or empty path, invalid input, or an I/O error.
pub fn record_state(
    pid: &str,
    state: impl Read,
    env: &dyn Fn(&str) -> Option<PathBuf>,
) -> Option<String> {
    let capture = env(CAPTURE_ENV).and_then(path::from_env_value)?;
    let pid = positive_pid(pid)?;
    let id = capture_id(&jzon::parse(&read_state(state)?).ok()?, "conversation_id")?;
    replace_slot(&capture, &format!("{pid}\n{id}")).ok()?;
    Some(id)
}

/// Read one byte past [`STATE_MAX`] to distinguish an input of exactly that length from a
/// longer one. Return `None` on excess input, invalid UTF-8, or a read error.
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

    /// Task leader PID for capture validation.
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

    /// On a fresh launch, ignore the generated ID because we cannot pin one. On resume,
    /// specify the conversation before the overlay. In both cases, set the paths to the
    /// capture file and the validator in the environment.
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

    /// Without a usable fleetcom executable, pass only `--no-server` and report why we
    /// skipped capture. On resume, keep `--resume <uuid>` before `--no-server`.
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

    /// Replace the entire slot with just the PID and conversation ID. Check for leftover
    /// bytes, temporary files, and any other session fields in the namespace.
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

        // After a switch, keep only the new conversation ID.
        assert_eq!(
            record(&cap, "4242", &agy_state(OTHER)).as_deref(),
            Some(OTHER)
        );
        assert_eq!(fs::read_to_string(&cap).unwrap(), format!("4242\n{OTHER}"));
    }

    /// On invalid input, neither create a slot nor overwrite an accepted ID. Expect an
    /// empty ID before the first prompt and during a switch in Agent View.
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
            // Never substitute `session_id` for a missing `conversation_id`.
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

    /// Require a positive decimal PID before replacing an accepted ID. We cannot verify
    /// ownership on read with any other stamp.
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

    /// Accept exactly [`STATE_MAX`] bytes and reject one byte more. Pad with whitespace
    /// to test the size limit with valid JSON on both sides of the boundary.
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

    /// Treat an empty capture path as unset. Without a path, write nothing even for a
    /// valid state. Expect a write error after removal of the namespace directory.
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

    /// Require the exact task leader PID. Reject a prefix or suffix match and refuse
    /// every capture without a known PID.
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

    /// Require exactly one strict UUID after the stamp because we use it in both the
    /// resume argv and the session file. Reject every incomplete prefix.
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

    /// Count a conversation as open only after accepting the capture.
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
