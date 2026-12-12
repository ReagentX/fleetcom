//! For managed launches, capture the assigned omp session ID rather than pinning one
//! with `--session-id` (available since omp 19.4.2). To use `--resume`, select an
//! existing session. For live capture, load an extension to report the top-level ID
//! on `session_start`, `session_switch`, `session_branch`, and `agent_end`.
//!
//! Report only IDs usable with `omp --resume`. Skip sub-agent sessions:
//! the same handlers are registered for them, but their IDs are not resumable.
//! Wait until the session file is created after the first assistant message.
//! For a fresh launch, no ID is captured until the end of the first turn.
//!
//! omp's IDs are `UUIDv7`. [`is_uuid`](super::is_uuid) validates the 8-4-4-4-12
//! lowercase-hex shape and not the version field, so they pass unchanged.

use std::path::Path;

use super::{CapturePaths, Harness, SpawnPlan, capture_id};

pub struct Omp;

impl Harness for Omp {
    fn shape(&self) -> (&'static str, &'static str) {
        ("omp", "--resume")
    }

    /// Load the capture extension with `-e`. Omit the session flag and read the
    /// assigned ID from capture.
    fn overlay(&self, capture: &CapturePaths, _home: Option<&Path>) -> SpawnPlan {
        SpawnPlan {
            args: vec!["-e".into(), capture.omp_capture.clone().into_os_string()],
            env: vec![capture.capture_env()],
            ..SpawnPlan::default()
        }
    }

    /// Return `sessionId` from a valid extension payload. Check the agent
    /// kind in the extension: without that field in the payload, the check
    /// cannot be repeated here.
    fn parse_capture(&self, payload: &str, _pid: Option<u32>) -> Option<String> {
        capture_id(&jzon::parse(payload).ok()?, "sessionId")
    }

    /// Accept any valid capture: the extension reports an ID only once its session file
    /// exists, so a `session_switch` from `/resume` names a resumable conversation before
    /// any turn runs in this process.
    fn opened_conversation(&self, payload: &str, pid: Option<u32>) -> bool {
        self.parse_capture(payload, pid).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::{
        Intent,
        fixtures::{ID, argv, paths},
        plan,
    };

    /// Valid `UUIDv7` used in capture payloads.
    const CAPTURED: &str = "01a0077c-e18e-7000-ae0b-016f4834b6e9";

    /// The extension path from [`paths`].
    const EXTENSION: &str = "/tmp/Application Support/omp-capture.js";

    /// For fresh launches, load only the extension and ignore the minted ID: capture the
    /// assigned ID instead. For resumes, specify the conversation first. Set the capture
    /// file in the environment in both cases.
    #[test]
    fn managed_argv_loads_the_extension_and_pins_nothing() {
        let fresh = plan(&Omp, &Intent::Fresh, Some(ID), &paths(), None);
        assert_eq!(fresh.args, argv(&["-e", EXTENSION]));
        assert_eq!(fresh.resume_id, None, "the minted id is ignored");
        assert_eq!(fresh.env, vec![paths().capture_env()]);

        let resume = plan(&Omp, &Intent::Resume(CAPTURED.into()), None, &paths(), None);
        assert_eq!(resume.args, argv(&["--resume", CAPTURED, "-e", EXTENSION]));
        assert_eq!(resume.resume_id.as_deref(), Some(CAPTURED));
        assert_eq!(resume.env, fresh.env);
    }

    /// Extract only a validated ID from the extension payload.
    #[test]
    fn parse_capture_returns_only_strict_ids() {
        let parse = |payload: &str| Omp.parse_capture(payload, None);
        for reason in [
            "session_start",
            "session_switch",
            "session_branch",
            "agent_end",
        ] {
            let payload = format!(
                r#"{{"reason":"{reason}","sessionId":"{CAPTURED}","sessionFile":"/s/2026-08-15T22-13-39-854Z_{CAPTURED}.jsonl","cwd":"/work/proj"}}"#
            );
            assert_eq!(parse(&payload).as_deref(), Some(CAPTURED));
        }

        assert_eq!(parse("not json"), None);
        assert_eq!(parse("{}"), None);
        assert_eq!(parse(r#"{"sessionId":"my session"}"#), None);
        assert_eq!(parse(r#"{"sessionId":"x'; rm -rf ~'"}"#), None);
        // Reject uppercase hex during UUID validation.
        assert_eq!(
            parse(&format!(r#"{{"sessionId":"{}"}}"#, CAPTURED.to_uppercase())),
            None
        );
        assert_eq!(parse(""), None);
    }

    /// Treat every accepted capture as an opened conversation, `session_switch` from
    /// `/resume` included, and nothing else.
    #[test]
    fn opened_conversation_follows_parse_capture() {
        let switch = format!(r#"{{"reason":"session_switch","sessionId":"{CAPTURED}"}}"#);
        assert!(Omp.opened_conversation(&switch, None));
        assert!(!Omp.opened_conversation(r#"{"sessionId":"my session"}"#, None));
        assert!(!Omp.opened_conversation("", None));
    }
}
