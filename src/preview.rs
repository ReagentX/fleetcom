//! Dashboard-preview resolution: one [`Preview`] per task, selected from
//! emulator state and stabilized with hold timers.
//! Liveness and outcome stay with the glyph and age columns.

use std::time::{Duration, Instant};

use crate::{
    harness::summary::{AWAITING_APPROVAL, RuleState, rule_awaits_user, rule_reports_working},
    protocol::{Preview, PreviewSource},
    terminal::program_status::{Kind, ProgramStatus, State},
};

// Holds use elapsed time because tick intervals range from the 8 ms frame
// minimum to the 200 ms idle backstop.

/// Minimum interval between title renders. Hold a title when only `working` changes;
/// compare the full `Preview` value.
const TITLE_MIN_HOLD: Duration = Duration::from_millis(500);

/// Hold duration before rendering a lower-ranked preview source.
const DEMOTION_HOLD: Duration = Duration::from_millis(600);

/// Preview text for an alternate-screen child with no usable title.
pub const MARKER: &str = "full-screen";

/// Read-only emulator state consumed by one preview-resolution step.
pub trait ScreenFacts {
    /// Change counter for all screen and status facts. Increment on each
    /// `process` call, sync-frame landing, and `resize`. Reuse the cached
    /// preview candidate while the revision is unchanged.
    fn revision(&self) -> u64;
    fn alternate_screen(&self) -> bool;
    fn title(&self) -> Option<&str>;
    /// Last sanitized primary-screen title. Retain across printable output and
    /// alternate-screen transitions; clear on empty title or full reset.
    fn primary_title(&self) -> Option<&str>;
    fn live_floor(&self) -> String;
    /// Every live-viewport row, trailing padding trimmed: the summary
    /// adapters' structural scan input.
    fn live_rows(&self) -> Vec<String>;
    /// The floor snapshotted at the most recent alt-screen exit: what the
    /// 1049l restore left visible; `None` before the first exit.
    fn alt_leave_floor(&self) -> Option<&str>;
    /// The status the program reported over OSC 7501; `None` when none was
    /// sent, or when it was cleared, reset by RIS, or set on the alternate
    /// screen by an alt session that has since ended.
    fn program_status(&self) -> Option<&ProgramStatus>;
}

/// Display-only status and model-label extraction for one agent CLI.
/// Require every adapter to implement `live_preview`. Return `None` from model-label
/// and title-normalization methods when an adapter has no value to report.
pub trait SummaryAdapter: Sync {
    /// Return normalized live status and its matcher ID when the expected
    /// chrome is present. `rows` contains live rows with trailing padding
    /// removed.
    fn live_preview(&self, rows: &[String]) -> Option<(String, &'static str)>;

    /// Return a model label from stable CLI chrome. Preview resolution prepends
    /// the label and ` · ` to the live status.
    fn model_label(&self, _rows: &[String]) -> Option<String> {
        None
    }

    /// Return normalized title text and classify the agent's activity as for an anchor
    /// rule. If no adapter recognizes a title on the alternate screen, keep
    /// the captured title verbatim as [`RuleState::Other`]. On the primary screen,
    /// ignore an unrecognized retained title and continue the cascade.
    fn normalize_title(&self, _title: &str) -> Option<(String, RuleState)> {
        None
    }
}

/// Resolve the instantaneous candidate in descending priority:
///
/// 1. program status: the state the program reported over OSC 7501
/// 2. summary adapter: the normalized live status when the CLI's working
///    structure is present
/// 3. alternate screen: the title while its epoch is current, else the marker
/// 4. primary title: the retained primary-screen title, only when the
///    adapter recognizes and normalizes it
/// 5. primary screen: the live floor
///
/// Classify tiers 1 and 2 as Anchor. Use reported status for activity. For a
/// state without text of its own, use the reported title; without a title, use
/// the preview text resolved from tiers 2–5. Prefer the text of an adapter row
/// for a turn in progress to the title: the current step is more specific than
/// the name of the whole conversation.
fn cascade(screen: &impl ScreenFacts, adapter: Option<&dyn SummaryAdapter>) -> Preview {
    let rows = viewport(screen, adapter);
    let Some(status) = screen.program_status() else {
        return screen_cascade(screen, adapter, &rows);
    };
    let with_label = |text| labeled(adapter.and_then(|a| a.model_label(&rows)), text);
    let (own, rule) = status_text(status);
    let text = match own {
        Some(text) => with_label(text),
        None => {
            let lower = screen_cascade(screen, adapter, &rows);
            // Check the source too: `working` is also set for a window title
            // with a spinner frame, and that is no adapter row.
            let turn_row = lower.source == PreviewSource::Anchor && lower.working;
            match &status.title {
                Some(title) if !turn_row => with_label(title.clone()),
                // Keep the model label already included at the qualifying lower tier.
                _ => lower.text,
            }
        }
    };
    Preview {
        text,
        source: PreviewSource::Anchor,
        rule: Some(rule),
        frozen: false,
        working: status.state == State::Working,
        awaits_user: matches!(status.state, State::Blocked(_)),
    }
}

/// Return the reported state's own preview text and rule ID, or `None` for text
/// when [`cascade`] must choose between the reported title and the screen.
/// Always return `None` for `idle`, even with `msg`. Treat `done` as idle with
/// optional message text: agents report it for different durations (until a
/// keypress, until the next prompt, or only while unfocused), so do not assign
/// it a separate activity state.
fn status_text(status: &ProgramStatus) -> (Option<String>, &'static str) {
    let msg = status.msg.clone();
    match status.state {
        State::Working => (msg, "osc7501:working"),
        State::Blocked(kind) => {
            let fallback = match kind {
                Some(Kind::Permission) => AWAITING_APPROVAL,
                Some(Kind::Question) => "awaiting answer",
                Some(Kind::Auth) => "awaiting sign-in",
                None => "awaiting input",
            };
            (
                Some(msg.unwrap_or_else(|| fallback.to_string())),
                "osc7501:blocked",
            )
        }
        State::Done => (msg, "osc7501:done"),
        State::Idle => (None, "osc7501:idle"),
        State::Error => (
            Some(msg.map_or_else(|| "error".to_string(), |m| format!("error: {m}"))),
            "osc7501:error",
        ),
    }
}

/// Prefix `text` with the adapter's model label, when there is one.
fn labeled(label: Option<String>, text: String) -> String {
    match label {
        Some(label) => format!("{label} · {text}"),
        None => text,
    }
}

/// The viewport rows for `adapter`, or none without one. Read them once per resolution
/// and share them between its matchers: each read walks every grid cell under the
/// emulator lock.
fn viewport(screen: &impl ScreenFacts, adapter: Option<&dyn SummaryAdapter>) -> Vec<String> {
    adapter.map(|_| screen.live_rows()).unwrap_or_default()
}

/// Tiers 2–5 of [`cascade`]: the candidate from the screen alone. `rows` is the
/// [`viewport`] for `adapter`.
fn screen_cascade(
    screen: &impl ScreenFacts,
    adapter: Option<&dyn SummaryAdapter>,
    rows: &[String],
) -> Preview {
    if let Some(adapter) = adapter
        && let Some((text, rule)) = adapter.live_preview(rows)
    {
        return Preview {
            text: labeled(adapter.model_label(rows), text),
            source: PreviewSource::Anchor,
            rule: Some(rule),
            frozen: false,
            // Keep `working` false for an unclassified rule.
            working: rule_reports_working(rule).unwrap_or(false),
            awaits_user: rule_awaits_user(rule),
        };
    }
    if screen.alternate_screen() {
        return match screen.title() {
            // The adapter normalizes CLI-specific title text, such as Claude's
            // rotating spinner prefix, so animation does not keep changing the
            // preview. Capture itself remains program-agnostic. Keep Title and
            // no rule ID: normalization does not make a title an anchor match.
            Some(text) => {
                let (text, state) = adapter
                    .and_then(|a| a.normalize_title(text))
                    .unwrap_or_else(|| (text.to_string(), RuleState::Other));
                titled(text, state)
            }
            None => Preview {
                text: MARKER.to_string(),
                source: PreviewSource::Marker,
                rule: None,
                frozen: false,
                working: false,
                awaits_user: false,
            },
        };
    }
    // A retained primary title may outlive the inline program that announced
    // it. Require adapter recognition instead of rendering it verbatim.
    if let Some(a) = adapter
        && let Some(title) = screen.primary_title()
        && let Some((text, state)) = a.normalize_title(title)
    {
        return titled(text, state);
    }
    // An indented status line can remain as the idle floor. Trim only the display
    // candidate: the emulator row must remain verbatim in `live_floor` for
    // teardown-snapshot comparison.
    Preview::floor(screen.live_floor().trim_start().to_string())
}

/// Build a Title-tier preview from normalized `text` and inferred agent `state`.
fn titled(text: String, state: RuleState) -> Preview {
    Preview {
        text,
        source: PreviewSource::Title,
        rule: None,
        frozen: false,
        working: state == RuleState::Working,
        awaits_user: state == RuleState::AwaitsUser,
    }
}

/// Per-task preview resolution state. Reset this state when replacing the `Task` on
/// rerun.
#[derive(Debug)]
pub struct PreviewState {
    rendered: Preview,
    /// Last cascade output, cached until the revision changes.
    candidate: Preview,
    /// Start of the demotion hold: the first resolution whose candidate ranked below
    /// the rendered source. Keep this timestamp when a lower-ranked candidate changes
    /// so repeated changes cannot postpone the hold's expiry. The timer measures how
    /// long no source of the rendered rank or higher has been available.
    downgrade_pending_since: Option<Instant>,
    /// Instant of the last rendered title: the min-hold deadline base.
    last_title_render: Option<Instant>,
    /// Revision at the last candidate resolution. Increment the revision in
    /// `process` for status records as well as screen changes; use it to
    /// invalidate the cached candidate. See [`ScreenFacts::revision`].
    last_revision: Option<u64>,
    /// Whether the rendered preview was committed on the alternate screen.
    /// Finalization combines this with the exit snapshot to detect a restored
    /// primary screen.
    rendered_under_alt: bool,
}

impl PreviewState {
    pub fn new() -> Self {
        let empty = Preview::floor(String::new());
        Self {
            rendered: empty.clone(),
            candidate: empty,
            downgrade_pending_since: None,
            last_title_render: None,
            last_revision: None,
            rendered_under_alt: false,
        }
    }

    /// Whether the preview froze: the caller's once-per-life finalize gate.
    pub fn finalized(&self) -> bool {
        self.rendered.frozen
    }

    /// The last preview committed for display on the dashboard.
    pub fn rendered(&self) -> &Preview {
        &self.rendered
    }

    /// Resolve the rendered preview against the current screen. Use the supplied
    /// `now` rather than reading the clock, so tests can control hold durations.
    /// Recompute the candidate only after a revision change; commit the cached
    /// value on hold expiry without a rescan. Use the same `adapter` throughout
    /// the task's lifetime.
    pub fn resolve(
        &mut self,
        now: Instant,
        screen: &impl ScreenFacts,
        adapter: Option<&dyn SummaryAdapter>,
    ) -> &Preview {
        if self.rendered.frozen {
            return &self.rendered;
        }
        let revision = screen.revision();
        if self.last_revision != Some(revision) {
            self.candidate = cascade(screen, adapter);
            self.last_revision = Some(revision);
        }
        self.step(now, screen.alternate_screen());
        &self.rendered
    }

    /// One pass of the candidate-vs-rendered transition table. `alt` is the
    /// alt bit of the screen this resolution ran against; every commit
    /// (demotion-hold expiries included) stamps it onto the render.
    fn step(&mut self, now: Instant, alt: bool) {
        use std::cmp::Ordering;
        match self.candidate.source.cmp(&self.rendered.source) {
            Ordering::Greater => {
                self.downgrade_pending_since = None;
                self.render(self.candidate.clone(), now, alt);
            }
            Ordering::Equal => {
                // Cancel pending demotion without a visible change when the rank
                // recovers.
                self.downgrade_pending_since = None;
                if self.candidate == self.rendered {
                    return;
                }
                match self.candidate.source {
                    // Static text: same source, same value.
                    PreviewSource::Marker => {}
                    // Min-hold: at most one rendered title change per `TITLE_MIN_HOLD`,
                    // the deadline fixed from the last render; commit the newest
                    // carried candidate at expiry.
                    PreviewSource::Title => {
                        let held = self
                            .last_title_render
                            .is_some_and(|t| now.duration_since(t) < TITLE_MIN_HOLD);
                        if !held {
                            self.render(self.candidate.clone(), now, alt);
                        }
                    }
                    // The floor is live output; anchor text changes are
                    // semantic (a new verb, a new completion row). Both
                    // render immediately.
                    PreviewSource::Floor | PreviewSource::Anchor => {
                        self.render(self.candidate.clone(), now, alt);
                    }
                }
            }
            Ordering::Less => {
                let since = *self.downgrade_pending_since.get_or_insert(now);
                if now.duration_since(since) >= DEMOTION_HOLD {
                    self.downgrade_pending_since = None;
                    self.render(self.candidate.clone(), now, alt);
                }
            }
        }
    }

    /// Commit `p` as the rendered preview under the screen mode that
    /// produced it; title renders stamp the min-hold deadline base.
    fn render(&mut self, p: Preview, now: Instant, alt: bool) {
        if p.source == PreviewSource::Title {
            self.last_title_render = Some(now);
        }
        self.rendered = p;
        self.rendered_under_alt = alt;
    }

    /// Freeze the preview once output is complete. Resolve the final screen
    /// without hold timers, retained primary titles, or reported program status:
    /// after child exit, disregard status such as `working` left by omp on SIGTERM.
    /// Retain the rendered preview when alternate-screen teardown restores only
    /// the snapshotted primary floor. Resolve a different final floor normally.
    /// Do nothing on repeated calls.
    pub fn finalize(&mut self, screen: &impl ScreenFacts, adapter: Option<&dyn SummaryAdapter>) {
        if self.rendered.frozen {
            return;
        }
        let alt_torn_down_at_exit = self.rendered_under_alt
            && !screen.alternate_screen()
            && screen
                .alt_leave_floor()
                .is_some_and(|snapshot| screen.live_floor() == snapshot);
        if alt_torn_down_at_exit {
            self.rendered.frozen = true;
            // The child has exited, so clear `working` and `awaits_user`.
            self.rendered.working = false;
            self.rendered.awaits_user = false;
            return;
        }
        let mut fin = screen_cascade(screen, adapter, &viewport(screen, adapter));
        if !screen.alternate_screen() && fin.source == PreviewSource::Title {
            // A working or waiting title may still be retained after child exit. Freeze
            // the visible floor instead.
            fin = screen_cascade(screen, None, &[]);
        }
        fin.frozen = true;
        // The child has exited, so clear `working` and `awaits_user`.
        fin.working = false;
        fin.awaits_user = false;
        self.rendered = fin;
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use base64::{Engine as _, engine::general_purpose::STANDARD as B64};

    use super::*;
    use crate::{
        emulator::Emulator,
        harness::summary::{AgySummary, ClaudeSummary, CodexSummary, GrokSummary, OmpSummary},
        testutil::corpus_emulator,
    };

    /// Synthetic screen facts with a floor-read counter for the
    /// revision-gate test. Every mutator bumps `revision`, matching the
    /// emulator's contract that no fact changes without a grid advance.
    struct FakeScreen {
        revision: u64,
        alt: bool,
        title: Option<String>,
        /// Last primary-screen title, mirroring `Emulator::primary_title`.
        primary_title: Option<String>,
        floor: String,
        /// Floor at the last `leave_alt`, mirroring the emulator's
        /// alt-exit snapshot.
        alt_leave_floor: Option<String>,
        /// OSC 7501 status, mirroring `Emulator::program_status`.
        program_status: Option<ProgramStatus>,
        floor_calls: Cell<usize>,
        row_calls: Cell<usize>,
    }

    impl FakeScreen {
        fn primary(floor: &str) -> Self {
            Self {
                revision: 1,
                alt: false,
                title: None,
                primary_title: None,
                floor: floor.into(),
                alt_leave_floor: None,
                program_status: None,
                floor_calls: Cell::new(0),
                row_calls: Cell::new(0),
            }
        }

        /// Build an alternate-screen fixture with `floor` on the primary screen and
        /// `title` captured on the alternate screen.
        fn alt_titled(floor: &str, title: &str) -> Self {
            let mut s = Self::primary(floor);
            s.enter_alt();
            s.set_title(title);
            s
        }

        /// Bump the revision alone: the emulator counts every grid advance.
        fn advance(&mut self) {
            self.revision += 1;
        }

        fn enter_alt(&mut self) {
            self.alt = true;
            self.advance();
        }

        fn leave_alt(&mut self) {
            self.alt = false;
            // The emulator snapshots the restored floor at the alt exit.
            self.alt_leave_floor = Some(self.floor.clone());
            self.advance();
        }

        fn set_title(&mut self, t: &str) {
            self.title = Some(t.into());
            self.advance();
        }

        fn clear_title(&mut self) {
            self.title = None;
            self.advance();
        }

        fn set_floor(&mut self, f: &str) {
            self.floor = f.into();
            self.advance();
        }

        fn set_primary_title(&mut self, t: &str) {
            self.primary_title = Some(t.into());
            self.advance();
        }

        fn set_status(&mut self, state: State, msg: Option<&str>) {
            self.set_titled_status(state, None, msg);
        }

        fn set_titled_status(&mut self, state: State, title: Option<&str>, msg: Option<&str>) {
            self.program_status = Some(ProgramStatus {
                state,
                title: title.map(str::to_string),
                msg: msg.map(str::to_string),
            });
            self.advance();
        }

        fn clear_status(&mut self) {
            self.program_status = None;
            self.advance();
        }
    }

    impl ScreenFacts for FakeScreen {
        fn revision(&self) -> u64 {
            self.revision
        }

        fn alternate_screen(&self) -> bool {
            self.alt
        }

        fn title(&self) -> Option<&str> {
            self.title.as_deref()
        }

        fn primary_title(&self) -> Option<&str> {
            self.primary_title.as_deref()
        }

        fn live_floor(&self) -> String {
            self.floor_calls.set(self.floor_calls.get() + 1);
            self.floor.clone()
        }

        fn live_rows(&self) -> Vec<String> {
            self.row_calls.set(self.row_calls.get() + 1);
            vec![self.floor.clone()]
        }

        fn alt_leave_floor(&self) -> Option<&str> {
            self.alt_leave_floor.as_deref()
        }

        fn program_status(&self) -> Option<&ProgramStatus> {
            self.program_status.as_ref()
        }
    }

    /// Fixed-output adapter: the cascade tests here cover the slot's
    /// plumbing (rank, label prefix, freeze), not extraction; that lives
    /// with the adapters in `harness::summary`.
    struct StubAdapter {
        live: Option<(&'static str, &'static str)>,
        label: Option<&'static str>,
        /// The working flag returned for every accepted title.
        title_working: bool,
    }

    impl StubAdapter {
        /// Build a stub adapter with a working status and the given model label.
        fn working(label: Option<&'static str>) -> Self {
            Self {
                live: Some(("Working", "stub:working")),
                label,
                title_working: false,
            }
        }

        /// Configure a stub adapter without an anchor and give each title the supplied
        /// working flag.
        fn titling(working: bool) -> Self {
            Self {
                live: None,
                label: None,
                title_working: working,
            }
        }
    }

    impl SummaryAdapter for StubAdapter {
        fn live_preview(&self, _rows: &[String]) -> Option<(String, &'static str)> {
            self.live.map(|(text, rule)| (text.to_string(), rule))
        }

        fn model_label(&self, _rows: &[String]) -> Option<String> {
            self.label.map(str::to_string)
        }

        /// Accept every title so rank tests can exercise the primary-title
        /// tier without a CLI-specific grammar.
        fn normalize_title(&self, title: &str) -> Option<(String, RuleState)> {
            let state = if self.title_working {
                RuleState::Working
            } else {
                RuleState::Other
            };
            Some((title.to_string(), state))
        }
    }

    /// Prefer the anchor tier over the title; include its rule ID and prepend the model
    /// label when available from the adapter.
    #[test]
    fn anchor_outranks_title_and_prepends_the_label() {
        let now = Instant::now();
        let mut st = PreviewState::new();
        let s = FakeScreen::alt_titled("shell", "app");
        let adapter = StubAdapter::working(Some("model-x"));
        let p = st.resolve(now, &s, Some(&adapter)).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.rule),
            (
                "model-x · Working",
                PreviewSource::Anchor,
                Some("stub:working")
            )
        );

        // Without a label, render the bare status for the anchor.
        let bare = StubAdapter::working(None);
        let mut st = PreviewState::new();
        let p = st.resolve(now, &s, Some(&bare)).clone();
        assert_eq!(p.text, "Working");
    }

    /// Check every status mapping, with and without `msg`, against a floor
    /// without an adapter, as for a hand-typed agent. Determine `working` from
    /// reported state alone and check agreement with the rule table.
    #[test]
    fn a_status_maps_every_state_to_an_anchor() {
        use Kind::{Auth, Permission, Question};
        let blocked = |k| State::Blocked(Some(k));
        let cases: [(State, Option<&str>, &str, &str); 16] = [
            (
                State::Working,
                Some("Compiling"),
                "Compiling",
                "osc7501:working",
            ),
            (State::Working, None, "last row", "osc7501:working"),
            (
                blocked(Permission),
                None,
                AWAITING_APPROVAL,
                "osc7501:blocked",
            ),
            (
                blocked(Question),
                None,
                "awaiting answer",
                "osc7501:blocked",
            ),
            (blocked(Auth), None, "awaiting sign-in", "osc7501:blocked"),
            (
                State::Blocked(None),
                None,
                "awaiting input",
                "osc7501:blocked",
            ),
            (
                blocked(Permission),
                Some("Allow bash"),
                "Allow bash",
                "osc7501:blocked",
            ),
            (
                blocked(Question),
                Some("Pick one"),
                "Pick one",
                "osc7501:blocked",
            ),
            (blocked(Auth), Some("Log in"), "Log in", "osc7501:blocked"),
            (
                State::Blocked(None),
                Some("Wait"),
                "Wait",
                "osc7501:blocked",
            ),
            (
                State::Done,
                Some("Turn complete"),
                "Turn complete",
                "osc7501:done",
            ),
            (State::Done, None, "last row", "osc7501:done"),
            (State::Idle, Some("ignored"), "last row", "osc7501:idle"),
            (State::Idle, None, "last row", "osc7501:idle"),
            (
                State::Error,
                Some("API Error"),
                "error: API Error",
                "osc7501:error",
            ),
            (State::Error, None, "error", "osc7501:error"),
        ];
        for (state, msg, text, rule) in cases {
            let mut s = FakeScreen::primary("last row");
            s.set_status(state, msg);
            let p = PreviewState::new()
                .resolve(Instant::now(), &s, None)
                .clone();
            let working = state == State::Working;
            assert_eq!(
                (p.text.as_str(), p.source, p.rule, p.working),
                (text, PreviewSource::Anchor, Some(rule), working),
                "{state:?} {msg:?}"
            );
            assert_eq!(rule_reports_working(rule), Some(working), "{rule}");
        }
    }

    /// Use text from the next qualifying tier when no message was reported,
    /// but determine activity from reported state.
    #[test]
    fn a_status_takes_its_text_from_every_lower_tier() {
        let resolve = |s: &FakeScreen, a: Option<&dyn SummaryAdapter>| {
            let p = PreviewState::new().resolve(Instant::now(), s, a).clone();
            (p.text, p.source, p.rule, p.working)
        };
        let working = |text: &str| {
            (
                text.to_string(),
                PreviewSource::Anchor,
                Some("osc7501:working"),
                true,
            )
        };

        // Keep the adapter anchor's model label prefix exactly once.
        let mut s = FakeScreen::alt_titled("shell", "app");
        s.set_status(State::Working, None);
        let adapter = StubAdapter::working(Some("model-x"));
        assert_eq!(resolve(&s, Some(&adapter)), working("model-x · Working"));

        // Alternate-screen title, verbatim without an adapter.
        assert_eq!(resolve(&s, None), working("app"));

        // Marker.
        let mut s = FakeScreen::primary("shell");
        s.enter_alt();
        s.set_status(State::Working, None);
        assert_eq!(resolve(&s, None), working(MARKER));

        // Recognized primary title.
        let mut s = FakeScreen::primary("shell");
        s.set_primary_title("π > fix parser");
        s.set_status(State::Working, None);
        assert_eq!(resolve(&s, Some(&OmpSummary)), working("fix parser"));

        // Floor.
        let mut s = FakeScreen::primary("last row");
        s.set_status(State::Working, None);
        assert_eq!(resolve(&s, None), working("last row"));

        // Keep the working anchor's text, but prefer reported idle activity.
        let mut s = FakeScreen::primary("✻ Hashing…");
        s.set_status(State::Idle, None);
        let spinner = StubAdapter {
            live: Some(("Hashing…", "claude:spinner")),
            label: None,
            title_working: false,
        };
        assert_eq!(
            resolve(&s, Some(&spinner)),
            (
                "Hashing…".to_string(),
                PreviewSource::Anchor,
                Some("osc7501:idle"),
                false
            )
        );
    }

    /// Prefix reported text with the adapter's model label. Keep the existing
    /// prefix when using text from an adapter anchor below it.
    #[test]
    fn a_status_prefixes_the_label_once() {
        let adapter = StubAdapter::working(Some("model-x"));
        let text = |state, msg| {
            let mut s = FakeScreen::alt_titled("shell", "app");
            s.set_status(state, msg);
            PreviewState::new()
                .resolve(Instant::now(), &s, Some(&adapter))
                .text
                .clone()
        };
        let permission = State::Blocked(Some(Kind::Permission));
        assert_eq!(text(permission, None), "model-x · awaiting approval");
        assert_eq!(text(permission, Some("Allow bash")), "model-x · Allow bash");
        assert_eq!(text(State::Working, Some("1 shell")), "model-x · 1 shell");
        assert_eq!(text(State::Error, None), "model-x · error");
        assert_eq!(text(State::Done, None), "model-x · Working");
        assert_eq!(text(State::Idle, Some("ignored")), "model-x · Working");
    }

    /// Cross every reported state with title, `msg`, and adapter: none, one with
    /// a turn-in-progress row, and one with a finished-turn row. Expect the title
    /// only for `working`, `done` and `idle`, only without a usable `msg`, and
    /// never over the turn-in-progress row. Expect no change to any other field.
    #[test]
    fn a_reported_title_fills_in_for_missing_text() {
        use Kind::{Auth, Permission, Question};
        let row = |text, rule| StubAdapter {
            live: Some((text, rule)),
            label: Some("model-x"),
            title_working: false,
        };
        let spinner = row("Hashing…", "claude:spinner");
        let ran = row("Ran ls", "codex:ran");
        let adapters: [Option<&dyn SummaryAdapter>; 3] = [None, Some(&spinner), Some(&ran)];

        // Expected text per adapter, in the order above.
        let own = |text: &str| {
            let labeled = format!("model-x · {text}");
            [text.to_string(), labeled.clone(), labeled]
        };
        let screen = ["last row", "model-x · Hashing…", "model-x · Ran ls"].map(String::from);
        let titled = ["Kite story", "model-x · Hashing…", "model-x · Kite story"].map(String::from);
        let msg = own("note");
        let blocked = |kind, text: &str| {
            let text = own(text);
            (
                State::Blocked(kind),
                "osc7501:blocked",
                [text.clone(), text, msg.clone(), msg.clone()],
            )
        };
        // Expected text with neither field, title, `msg`, and both.
        let cases = [
            (
                State::Working,
                "osc7501:working",
                [screen.clone(), titled.clone(), msg.clone(), msg.clone()],
            ),
            (
                State::Done,
                "osc7501:done",
                [screen.clone(), titled.clone(), msg.clone(), msg.clone()],
            ),
            (
                State::Idle,
                "osc7501:idle",
                [
                    screen.clone(),
                    titled.clone(),
                    screen.clone(),
                    titled.clone(),
                ],
            ),
            blocked(Some(Permission), AWAITING_APPROVAL),
            blocked(Some(Question), "awaiting answer"),
            blocked(Some(Auth), "awaiting sign-in"),
            blocked(None, "awaiting input"),
            (
                State::Error,
                "osc7501:error",
                [
                    own("error"),
                    own("error"),
                    own("error: note"),
                    own("error: note"),
                ],
            ),
        ];
        let fields = [
            (None, None),
            (Some("Kite story"), None),
            (None, Some("note")),
            (Some("Kite story"), Some("note")),
        ];
        for (state, rule, expected) in cases {
            for ((title, msg), texts) in fields.into_iter().zip(expected) {
                for (i, (adapter, text)) in adapters.into_iter().zip(texts).enumerate() {
                    let mut s = FakeScreen::primary("last row");
                    s.set_titled_status(state, title, msg);
                    assert_eq!(
                        PreviewState::new().resolve(Instant::now(), &s, adapter),
                        &Preview {
                            text,
                            source: PreviewSource::Anchor,
                            rule: Some(rule),
                            frozen: false,
                            working: state == State::Working,
                            awaits_user: matches!(state, State::Blocked(_)),
                        },
                        "{state:?} title={title:?} msg={msg:?} adapter {i}"
                    );
                }
            }
        }
    }

    /// Read the viewport once per changed revision with an adapter, whichever tier supplies
    /// the text, and never without one. Expect no read while the revision is unchanged, and
    /// one at finalization.
    #[test]
    fn the_viewport_is_read_once_per_revision() {
        let row = |live| StubAdapter {
            live,
            label: Some("model-x"),
            title_working: false,
        };
        let adapters = [
            row(None),
            row(Some(("Hashing…", "claude:spinner"))),
            row(Some(("Ran ls", "codex:ran"))),
        ];
        let statuses = [
            None,
            Some((State::Working, None, None)),
            Some((State::Working, Some("Kite story"), None)),
            Some((State::Idle, Some("Kite story"), None)),
            Some((State::Done, Some("Kite story"), Some("note"))),
            Some((State::Blocked(None), None, None)),
            Some((State::Error, None, Some("note"))),
        ];
        for status in statuses {
            let screen = || {
                let mut s = FakeScreen::primary("last row");
                if let Some((state, title, msg)) = status {
                    s.set_titled_status(state, title, msg);
                }
                s
            };
            for (i, adapter) in adapters.iter().enumerate() {
                let (mut s, mut st) = (screen(), PreviewState::new());
                st.resolve(Instant::now(), &s, Some(adapter));
                assert_eq!(s.row_calls.get(), 1, "{status:?} adapter {i}");
                st.resolve(Instant::now(), &s, Some(adapter));
                assert_eq!(s.row_calls.get(), 1, "{status:?} adapter {i}: unchanged");
                s.advance();
                st.resolve(Instant::now(), &s, Some(adapter));
                assert_eq!(s.row_calls.get(), 2, "{status:?} adapter {i}: changed");
                st.finalize(&s, Some(adapter));
                assert_eq!(s.row_calls.get(), 3, "{status:?} adapter {i}: finalized");
            }
            let s = screen();
            PreviewState::new().resolve(Instant::now(), &s, None);
            assert_eq!(s.row_calls.get(), 0, "{status:?} without an adapter");
        }
    }

    /// Prefer the reported title to every lower tier except a turn-in-progress
    /// row, including a window title that is itself classified as working.
    #[test]
    fn a_reported_title_outranks_the_lower_tiers() {
        let text = |s: &mut FakeScreen, a: Option<&dyn SummaryAdapter>| {
            s.set_titled_status(State::Working, Some("Kite story"), None);
            PreviewState::new()
                .resolve(Instant::now(), s, a)
                .text
                .clone()
        };
        let spinning = StubAdapter::titling(true);

        let mut alt = FakeScreen::alt_titled("shell", "app");
        assert_eq!(text(&mut alt, None), "Kite story", "window title");
        assert_eq!(
            text(&mut alt, Some(&spinning)),
            "Kite story",
            "working window title"
        );

        let mut marker = FakeScreen::primary("shell");
        marker.enter_alt();
        assert_eq!(text(&mut marker, None), "Kite story", "marker");

        let mut retained = FakeScreen::primary("shell");
        retained.set_primary_title("app");
        assert_eq!(
            text(&mut retained, Some(&spinning)),
            "Kite story",
            "retained primary title"
        );

        // A stale menu row is no turn in progress, and neither is an
        // unclassified rule.
        for rule in ["claude:approval-menu", "stub:working"] {
            let adapter = StubAdapter {
                live: Some(("row", rule)),
                label: None,
                title_working: false,
            };
            let mut s = FakeScreen::primary("shell");
            assert_eq!(text(&mut s, Some(&adapter)), "Kite story", "{rule}");
        }

        // Prefix the label even when no adapter row matched.
        let label_only = StubAdapter {
            live: None,
            label: Some("model-x"),
            title_working: false,
        };
        let mut s = FakeScreen::primary("shell");
        assert_eq!(text(&mut s, Some(&label_only)), "model-x · Kite story");
    }

    /// Follow one agy session, typed by hand, through the emulator. Return to
    /// the screen's text at the first record without a title: the user opened
    /// a new conversation.
    #[test]
    fn a_reported_title_ends_with_its_conversation() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut emu = Emulator::new(24, 80, 100);
        emu.process(b"last row\r\n");
        let title = B64.encode("Write a kite story");
        let msg = B64.encode("two");
        for (fields, text, rule) in [
            ("state=working".to_string(), "last row", "osc7501:working"),
            (
                format!("state=working:title={title}"),
                "Write a kite story",
                "osc7501:working",
            ),
            (
                format!("state=done:title={title}:msg={msg}"),
                "two",
                "osc7501:done",
            ),
            (
                format!("state=idle:title={title}"),
                "Write a kite story",
                "osc7501:idle",
            ),
            ("state=idle".to_string(), "last row", "osc7501:idle"),
        ] {
            emu.process(format!("\x1b]7501;{fields}:app=antigravity\x07").as_bytes());
            let p = st.resolve(t0, &emu, None);
            assert_eq!(
                (p.text.as_str(), p.source, p.rule),
                (text, PreviewSource::Anchor, Some(rule)),
                "{fields}"
            );
        }
    }

    /// Ignore the title of an id-scoped record once an id-less record has
    /// arrived, whether or not that record had a title.
    #[test]
    fn a_child_title_never_reaches_the_preview() {
        let title = B64.encode("Write a kite story");
        let child = B64.encode("Run two sequential sleeps");
        for (main, text) in [
            ("state=working:app=claude-code".to_string(), "last row"),
            (
                format!("state=working:app=antigravity:title={title}"),
                "Write a kite story",
            ),
        ] {
            let mut st = PreviewState::new();
            let mut emu = Emulator::new(24, 80, 100);
            emu.process(b"last row\r\n");
            emu.process(format!("\x1b]7501;{main}\x07").as_bytes());
            let before = st.resolve(Instant::now(), &emu, None).clone();
            assert_eq!(before.text, text, "premise: {main}");
            for state in ["working", "idle", "done", "blocked", "error", "clear"] {
                emu.process(format!("\x1b]7501;state={state}:id=a26:title={child}\x07").as_bytes());
                assert_eq!(
                    st.resolve(Instant::now(), &emu, None),
                    &before,
                    "{main}, then child {state}"
                );
            }
        }
    }

    /// claude, codex, grok and omp send no title on id-less records: under
    /// `working`, `done` and `idle` without `msg`, expect exactly the text
    /// resolved from the screen before any record.
    #[test]
    fn untitled_agents_keep_the_screen_text() {
        let agents: [(&str, &dyn SummaryAdapter, [&[u8]; 2]); 4] = [
            (
                "claude-code",
                &ClaudeSummary,
                [
                    include_bytes!("../tests/corpus/preview_claude_working.bin"),
                    include_bytes!("../tests/corpus/preview_claude_waiting.bin"),
                ],
            ),
            (
                "codex",
                &CodexSummary,
                [
                    include_bytes!("../tests/corpus/preview_codex_working.bin"),
                    include_bytes!("../tests/corpus/preview_codex_ran.bin"),
                ],
            ),
            (
                "grok",
                &GrokSummary,
                [
                    include_bytes!("../tests/corpus/preview_grok_working.bin"),
                    include_bytes!("../tests/corpus/preview_grok_idle_titled.bin"),
                ],
            ),
            (
                "omp",
                &OmpSummary,
                [
                    include_bytes!("../tests/corpus/preview_omp_working_titled.bin"),
                    include_bytes!("../tests/corpus/preview_omp_idle_titled.bin"),
                ],
            ),
        ];
        for (app, adapter, fixtures) in agents {
            for (i, fixture) in fixtures.into_iter().enumerate() {
                let mut emu = corpus_emulator();
                emu.process(fixture);
                let screen = PreviewState::new()
                    .resolve(Instant::now(), &emu, Some(adapter))
                    .clone();
                assert!(
                    !screen.text.is_empty() && screen.text != MARKER,
                    "premise: {app} {i}: {screen:?}"
                );
                for (state, rule) in [
                    ("working", "osc7501:working"),
                    ("done", "osc7501:done"),
                    ("idle", "osc7501:idle"),
                ] {
                    emu.process(format!("\x1b]7501;state={state}:app={app}\x07").as_bytes());
                    assert_eq!(
                        PreviewState::new().resolve(Instant::now(), &emu, Some(adapter)),
                        &Preview {
                            text: screen.text.clone(),
                            source: PreviewSource::Anchor,
                            rule: Some(rule),
                            frozen: false,
                            working: state == "working",
                            awaits_user: false,
                        },
                        "{app} {i} {state}"
                    );
                }
            }
        }
    }

    /// Combine agy's screens with its records. Prefer the status row to the title, and
    /// the title to the program's name, which is used only without either. No status
    /// row is painted while a reply streams: expect the title then, still as working.
    #[test]
    fn agy_screens_combine_with_its_records() {
        let working = &include_bytes!("../tests/corpus/preview_agy_working.bin")[..];
        let idle = &include_bytes!("../tests/corpus/preview_agy_idle.bin")[..];
        let done = &include_bytes!("../tests/corpus/preview_agy_done.bin")[..];
        // Reply text directly above the composer, as in a streaming turn.
        let reply = &include_bytes!("../tests/corpus/preview_agy_subagent.bin")[..];
        let approval = &include_bytes!("../tests/corpus/preview_agy_approval.bin")[..];
        let dialog = &include_bytes!("../tests/corpus/preview_agy_model_dialog.bin")[..];

        let title = format!(":title={}", B64.encode("Kite story"));
        let both = format!("{title}:msg={}", B64.encode("Run echo?"));
        for (name, screen, state, fields, text) in [
            ("working", working, "working", "", "Running command..."),
            ("working", working, "working", &title, "Running command..."),
            ("idle", idle, "idle", "", "Antigravity CLI"),
            ("idle", idle, "idle", &title, "Kite story"),
            ("done", done, "done", &title, "Kite story"),
            ("done", done, "done", &both, "Run echo?"),
            ("reply", reply, "working", "", "Antigravity CLI"),
            ("reply", reply, "working", &title, "Kite story"),
            ("approval", approval, "blocked", &both, "Run echo?"),
            ("dialog", dialog, "idle", &title, "Kite story"),
        ] {
            let mut emu = corpus_emulator();
            emu.process(screen);
            emu.process(format!("\x1b]7501;state={state}{fields}:app=antigravity\x07").as_bytes());
            let p = PreviewState::new()
                .resolve(Instant::now(), &emu, Some(&AgySummary))
                .clone();
            assert_eq!(
                (p.text, p.source, p.working, p.awaits_user),
                (
                    format!("Gemini Helium (low) · {text}"),
                    PreviewSource::Anchor,
                    state == "working",
                    state == "blocked"
                ),
                "{name} {state} {fields:?}"
            );
        }
    }

    /// Recompute the candidate after a status change on an otherwise static
    /// screen. Apply the standard demotion hold after clearing the status.
    #[test]
    fn a_status_change_on_a_static_screen_re_resolves() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::primary("last row");
        assert_eq!(st.resolve(t0, &s, None).source, PreviewSource::Floor);

        // Increment the revision in `set_status`, as in `Emulator::process`
        // when parsing a status record.
        s.set_status(State::Blocked(Some(Kind::Permission)), None);
        let p = st.resolve(t0, &s, None).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.rule),
            (
                AWAITING_APPROVAL,
                PreviewSource::Anchor,
                Some("osc7501:blocked")
            )
        );

        s.clear_status();
        assert_eq!(st.resolve(t0, &s, None).source, PreviewSource::Anchor);
        let p = st.resolve(t0 + DEMOTION_HOLD, &s, None).clone();
        assert_eq!(
            (p.text.as_str(), p.source),
            ("last row", PreviewSource::Floor)
        );
    }

    /// Recompute the candidate after parsing only a 7501 record, even without
    /// visible screen changes. Check with the real emulator.
    #[test]
    fn a_record_alone_re_resolves_through_the_emulator() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut emu = Emulator::new(24, 80, 100);
        emu.process(b"last row\r\n");
        assert_eq!(st.resolve(t0, &emu, None).source, PreviewSource::Floor);

        emu.process(b"\x1b]7501;state=working:app=x\x07");
        let p = st.resolve(t0, &emu, None).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.rule, p.working),
            (
                "last row",
                PreviewSource::Anchor,
                Some("osc7501:working"),
                true
            )
        );
    }

    /// Disregard reported status when finalizing the preview after child exit.
    #[test]
    fn finalize_ignores_the_status() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::primary("running");
        s.set_status(State::Working, Some("Compiling"));
        assert_eq!(
            st.resolve(t0, &s, None).rule,
            Some("osc7501:working"),
            "premise: the status rendered"
        );

        st.finalize(&s, None);
        let p = st.resolve(t0, &s, None).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.rule, p.frozen, p.working),
            ("running", PreviewSource::Floor, None, true, false)
        );
    }

    /// A lost anchor is a demotion: the title returns only after the hold,
    /// exactly like any other rank drop.
    #[test]
    fn anchor_loss_demotes_through_the_hold() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::alt_titled("shell", "app");
        let working = StubAdapter::working(None);
        st.resolve(t0, &s, Some(&working));

        let idle = StubAdapter::titling(false);
        s.advance();
        assert_eq!(
            st.resolve(t0, &s, Some(&idle)).source,
            PreviewSource::Anchor,
            "a lost anchor must not demote instantly"
        );
        let p = st.resolve(t0 + DEMOTION_HOLD, &s, Some(&idle)).clone();
        assert_eq!((p.text.as_str(), p.source), ("app", PreviewSource::Title));
    }

    /// Finalization's re-resolve includes the anchor tier: a completion row
    /// present on the final primary screen freezes as an Anchor preview.
    #[test]
    fn finalize_freezes_the_final_anchor() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::primary("building");
        let adapter = StubAdapter {
            live: Some(("Ran echo ok", "stub:ran")),
            label: None,
            title_working: false,
        };
        st.resolve(t0, &s, None);

        s.advance();
        st.finalize(&s, Some(&adapter));
        let p = st.resolve(t0, &s, Some(&adapter)).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.rule, p.frozen),
            ("Ran echo ok", PreviewSource::Anchor, Some("stub:ran"), true)
        );
    }

    /// Check `working` at each winning tier: read anchors from the rule table and titles
    /// from the adapter; expect `false` for verbatim titles, markers, and floors.
    #[test]
    fn working_follows_the_winning_tier() {
        let now = Instant::now();
        let alt = FakeScreen::alt_titled("shell", "app");
        let working = |s: &FakeScreen, a: Option<&dyn SummaryAdapter>| {
            PreviewState::new().resolve(now, s, a).working
        };

        // Require working anchor rules to set the flag and completion rules to clear it.
        let spinner = StubAdapter {
            live: Some(("Hashing…", "claude:spinner")),
            label: None,
            title_working: false,
        };
        let ran = StubAdapter {
            live: Some(("Ran ls", "codex:ran")),
            label: None,
            title_working: false,
        };
        assert!(working(&alt, Some(&spinner)), "anchor: working rule");
        assert!(!working(&alt, Some(&ran)), "anchor: completion rule");

        // Use the adapter's flag for normalized titles; leave verbatim titles false.
        assert!(
            working(&alt, Some(&StubAdapter::titling(true))),
            "title: true"
        );
        assert!(
            !working(&alt, Some(&StubAdapter::titling(false))),
            "title: false"
        );
        assert!(!working(&alt, None), "verbatim title");
        let mut retained = FakeScreen::primary("shell");
        retained.set_primary_title("app");
        assert!(
            working(&retained, Some(&StubAdapter::titling(true))),
            "retained primary title"
        );

        // Keep the flag false for markers and floors, which carry no agent-state evidence.
        let mut bare = FakeScreen::primary("shell");
        bare.enter_alt();
        assert!(!working(&bare, None), "marker");
        assert!(!working(&FakeScreen::primary("shell"), None), "floor");
    }

    /// Check that both finalization paths clear `working`: retaining an alternate-screen
    /// render and resolving a final screen whose anchor carries a working rule.
    #[test]
    fn finalize_clears_working() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::alt_titled("prelaunch junk", "agent: working");
        let titled = StubAdapter::titling(true);
        assert!(
            st.resolve(t0, &s, Some(&titled)).working,
            "premise: the title reported working"
        );
        s.leave_alt();
        st.finalize(&s, Some(&titled));
        let p = st.resolve(t0, &s, Some(&titled)).clone();
        assert_eq!(
            (p.text.as_str(), p.frozen, p.working),
            ("agent: working", true, false),
            "the retained render must drop the flag"
        );

        let mut st = PreviewState::new();
        let s = FakeScreen::primary("✻ Hashing…");
        let spinner = StubAdapter {
            live: Some(("Hashing…", "claude:spinner")),
            label: None,
            title_working: false,
        };
        st.finalize(&s, Some(&spinner));
        let p = st.resolve(t0, &s, Some(&spinner)).clone();
        assert_eq!(
            (p.rule, p.frozen, p.working),
            (Some("claude:spinner"), true, false),
            "a frozen anchor reports nothing even under a working rule"
        );
    }

    /// Each cascade tier maps one emulator fact to one source.
    #[test]
    fn cascade_maps_screen_facts_to_sources() {
        let now = Instant::now();

        let mut st = PreviewState::new();
        let s = FakeScreen::primary("last row");
        let p = st.resolve(now, &s, None).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.frozen),
            ("last row", PreviewSource::Floor, false)
        );

        let mut st = PreviewState::new();
        let s = FakeScreen::alt_titled("shell", "app");
        let p = st.resolve(now, &s, None).clone();
        assert_eq!((p.text.as_str(), p.source), ("app", PreviewSource::Title));

        let mut st = PreviewState::new();
        let mut s = FakeScreen::primary("shell");
        s.enter_alt();
        let p = st.resolve(now, &s, None).clone();
        assert_eq!((p.text.as_str(), p.source), (MARKER, PreviewSource::Marker));

        let mut st = PreviewState::new();
        let s = FakeScreen::primary("");
        let p = st.resolve(now, &s, None).clone();
        assert_eq!((p.text.as_str(), p.source), ("", PreviewSource::Floor));
    }

    /// Render the label from a retained omp idle title through the title tier.
    #[test]
    fn a_recognized_primary_title_renders_normalized() {
        let now = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::primary("shell");
        s.set_primary_title("π > fix parser");
        let p = st.resolve(now, &s, Some(&OmpSummary)).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.rule, p.frozen),
            ("fix parser", PreviewSource::Title, None, false)
        );
    }

    /// Use the floor when a retained primary title is rejected by the adapter.
    #[test]
    fn a_refused_primary_title_falls_to_the_floor() {
        let now = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::primary("shell");
        s.set_primary_title("fleetcom");
        let p = st.resolve(now, &s, Some(&CodexSummary)).clone();
        assert_eq!((p.text.as_str(), p.source), ("shell", PreviewSource::Floor));
    }

    /// Use the floor for a retained primary title without an adapter.
    #[test]
    fn a_primary_title_without_an_adapter_falls_to_the_floor() {
        let now = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::primary("shell");
        s.set_primary_title("π > fix parser");
        let p = st.resolve(now, &s, None).clone();
        assert_eq!((p.text.as_str(), p.source), ("shell", PreviewSource::Floor));
    }

    /// The anchor tier outranks a recognized primary title.
    #[test]
    fn an_anchor_outranks_the_primary_title() {
        let now = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::primary("shell");
        s.set_primary_title("π ⠋ fix parser");
        let adapter = StubAdapter::working(None);
        let p = st.resolve(now, &s, Some(&adapter)).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.rule),
            ("Working", PreviewSource::Anchor, Some("stub:working"))
        );
    }

    /// A primary-title change arrives with the grid advance that parsed it;
    /// the revision bump recomputes the candidate and the min-hold governs
    /// the re-render.
    #[test]
    fn a_primary_title_change_recomputes_the_candidate() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::primary("shell");
        s.set_primary_title("π > one");
        assert_eq!(st.resolve(t0, &s, Some(&OmpSummary)).text, "one");

        s.set_primary_title("π > two");
        let p = st
            .resolve(t0 + TITLE_MIN_HOLD, &s, Some(&OmpSummary))
            .clone();
        assert_eq!(
            (p.text.as_str(), p.source),
            ("two", PreviewSource::Title),
            "the changed slot must recompute the candidate"
        );
    }

    /// Render rank increases in the same resolution step.
    #[test]
    fn promotion_renders_immediately() {
        let now = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::primary("building");
        assert_eq!(st.resolve(now, &s, None).source, PreviewSource::Floor);

        s.enter_alt();
        let p = st.resolve(now, &s, None).clone();
        assert_eq!((p.text.as_str(), p.source), (MARKER, PreviewSource::Marker));

        s.set_title("app");
        let p = st.resolve(now, &s, None).clone();
        assert_eq!((p.text.as_str(), p.source), ("app", PreviewSource::Title));
    }

    /// Hold the rendered preview through `DEMOTION_HOLD` on demotion; commit at expiry.
    #[test]
    fn demotion_commits_only_after_the_hold() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::alt_titled("shell", "app");
        st.resolve(t0, &s, None);

        s.clear_title();
        assert_eq!(
            st.resolve(t0, &s, None).source,
            PreviewSource::Title,
            "a demotion must not render instantly"
        );
        let inside = t0 + DEMOTION_HOLD - Duration::from_millis(1);
        assert_eq!(st.resolve(inside, &s, None).source, PreviewSource::Title);
        let p = st.resolve(t0 + DEMOTION_HOLD, &s, None).clone();
        assert_eq!((p.text.as_str(), p.source), (MARKER, PreviewSource::Marker));
    }

    /// A rank≥ candidate inside the hold cancels the pending demotion with
    /// no visible change, and a fresh demotion gets its own full window.
    #[test]
    fn rank_recovery_inside_the_hold_cancels_pending() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut st = PreviewState::new();
        let mut s = FakeScreen::alt_titled("shell", "app");
        st.resolve(t0, &s, None);

        s.clear_title();
        st.resolve(t0, &s, None);
        // The title returns inside the hold: cancel, no visible change.
        s.set_title("app");
        let p = st.resolve(t0 + ms(300), &s, None).clone();
        assert_eq!((p.text.as_str(), p.source), ("app", PreviewSource::Title));

        // The next demotion starts a new hold interval.
        s.clear_title();
        st.resolve(t0 + ms(400), &s, None);
        assert_eq!(
            st.resolve(t0 + ms(900), &s, None).source,
            PreviewSource::Title,
            "the canceled hold must not shorten the fresh one"
        );
        assert_eq!(
            st.resolve(t0 + ms(1_000), &s, None).source,
            PreviewSource::Marker
        );
    }

    /// Keep the demotion timer unchanged across pending-candidate changes; commit the
    /// latest stored candidate at expiry.
    #[test]
    fn flapping_pending_keeps_the_timer_and_commits_the_latest() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::alt_titled("shell", "app");
        st.resolve(t0, &s, None);

        // First demoted candidate: the marker.
        s.clear_title();
        st.resolve(t0, &s, None);
        // Change the pending candidate to a floor; keep the timer at t0.
        s.leave_alt();
        s.set_floor("done 3 tests");
        assert_eq!(
            st.resolve(t0 + Duration::from_millis(300), &s, None).source,
            PreviewSource::Title
        );
        let p = st.resolve(t0 + DEMOTION_HOLD, &s, None).clone();
        assert_eq!(
            (p.text.as_str(), p.source),
            ("done 3 tests", PreviewSource::Floor),
            "the latest pending candidate commits, not the first"
        );
    }

    /// Defer rendering for two title changes inside `TITLE_MIN_HOLD`; commit the newest
    /// carried candidate at the deadline.
    #[test]
    fn title_changes_render_at_most_once_per_min_hold() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut st = PreviewState::new();
        let mut s = FakeScreen::alt_titled("shell", "one");
        assert_eq!(st.resolve(t0, &s, None).text, "one");

        s.set_title("two");
        assert_eq!(st.resolve(t0 + ms(200), &s, None).text, "one");
        s.set_title("three");
        assert_eq!(st.resolve(t0 + ms(300), &s, None).text, "one");
        assert_eq!(
            st.resolve(t0 + TITLE_MIN_HOLD, &s, None).text,
            "three",
            "the newest candidate wins at the deadline"
        );
    }

    /// Same-source floor text is live output: it renders immediately.
    #[test]
    fn floor_text_renders_immediately() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::primary("compiling foo");
        assert_eq!(st.resolve(t0, &s, None).text, "compiling foo");
        s.set_floor("compiling bar");
        assert_eq!(st.resolve(t0, &s, None).text, "compiling bar");
    }

    /// With an unchanged resolution key, retain the candidate without re-reading the
    /// grid; recompute on a revision bump.
    #[test]
    fn unchanged_key_skips_the_candidate_recompute() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut st = PreviewState::new();
        let mut s = FakeScreen::primary("steady");
        st.resolve(t0, &s, None);
        assert_eq!(s.floor_calls.get(), 1);

        st.resolve(t0 + ms(200), &s, None);
        assert_eq!(s.floor_calls.get(), 1, "unchanged key must not re-read");

        s.advance();
        st.resolve(t0 + ms(400), &s, None);
        assert_eq!(s.floor_calls.get(), 2, "a revision bump must recompute");
    }

    /// A resize invalidates the key and recomputes the reflowed floor even
    /// when the alternate-screen state and title are unchanged.
    #[test]
    fn a_resize_shaped_revision_bump_recomputes_the_candidate() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::primary("a long row that fit");
        assert_eq!(st.resolve(t0, &s, None).text, "a long row that fit");

        s.set_floor("a long row");
        assert_eq!(
            st.resolve(t0, &s, None).text,
            "a long row",
            "the reflowed floor must render, not the carried candidate"
        );
    }

    /// Primary-at-exit finalization re-resolves: output that landed after
    /// the last resolution tick reaches the frozen preview.
    #[test]
    fn finalize_re_resolves_a_primary_screen() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::primary("running");
        st.resolve(t0, &s, None);

        s.set_floor("test result: ok");
        st.finalize(&s, None);
        let p = st.resolve(t0, &s, None).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.frozen),
            ("test result: ok", PreviewSource::Floor, true)
        );
    }

    /// Alternate-screen teardown with an unchanged restored primary floor
    /// retains and freezes the last rendered preview.
    #[test]
    fn finalize_keeps_the_rendered_preview_across_alt_teardown() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::alt_titled("prelaunch junk", "agent: working");
        st.resolve(t0, &s, None);

        // Apply the exit's 1049l without an intervening live resolution.
        s.leave_alt();
        st.finalize(&s, None);
        let p = st.resolve(t0, &s, None).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.frozen),
            ("agent: working", PreviewSource::Title, true)
        );

        s.set_floor("stray");
        assert_eq!(
            st.resolve(t0 + Duration::from_secs(5), &s, None).text,
            "agent: working",
            "resolution must short-circuit to the frozen value"
        );
    }

    /// A resolution between alternate-screen teardown and reader EOF retains
    /// the alternate-screen render through the demotion hold and finalization.
    #[test]
    fn finalize_keeps_the_render_when_a_resolve_saw_the_teardown() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::alt_titled("prelaunch junk", "agent: working");
        st.resolve(t0, &s, None);

        // Apply teardown and resolve on a tick before output completion.
        s.leave_alt();
        let p = st.resolve(t0, &s, None).clone();
        assert_eq!(
            p.source,
            PreviewSource::Title,
            "premise: the demotion hold keeps the title rendered"
        );

        st.finalize(&s, None);
        let p = st.resolve(t0, &s, None).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.frozen),
            ("agent: working", PreviewSource::Title, true)
        );
    }

    /// When the demotion hold commits a primary-screen floor after teardown,
    /// finalization resolves the final primary screen.
    #[test]
    fn finalize_trusts_the_screen_after_a_primary_commit() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::alt_titled("prelaunch junk", "agent: working");
        st.resolve(t0, &s, None);

        // The child returns to the primary screen and keeps printing; the
        // hold expires and commits the floor, stamped primary.
        s.leave_alt();
        s.set_floor("wrote 12 files");
        st.resolve(t0, &s, None);
        let p = st.resolve(t0 + DEMOTION_HOLD, &s, None).clone();
        assert_eq!(
            (p.text.as_str(), p.source),
            ("wrote 12 files", PreviewSource::Floor),
            "premise: the hold committed the primary floor"
        );

        s.set_floor("exit summary");
        st.finalize(&s, None);
        let p = st.resolve(t0 + DEMOTION_HOLD, &s, None).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.frozen),
            ("exit summary", PreviewSource::Floor, true),
            "the primary-stamped render must not resurrect the title"
        );
    }

    /// Primary output written after alternate-screen teardown changes the
    /// snapshotted floor and is frozen even inside the demotion hold.
    #[test]
    fn finalize_freezes_primary_output_written_after_teardown() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::alt_titled("prelaunch junk", "agent: working");
        st.resolve(t0, &s, None);

        // Teardown observed (snapshot: "prelaunch junk"), title still held.
        s.leave_alt();
        assert_eq!(st.resolve(t0, &s, None).source, PreviewSource::Title);

        // Write a real final line before exit, inside the hold.
        s.set_floor("done");
        st.finalize(&s, None);
        let p = st.resolve(t0, &s, None).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.frozen),
            ("done", PreviewSource::Floor, true),
            "legitimate primary output must not be discarded"
        );
    }

    /// Control-only chunks after teardown can advance the revision without
    /// moving the floor. Finalization compares visible content and retains
    /// the held preview.
    #[test]
    fn finalize_holds_through_control_only_output_after_teardown() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::alt_titled("prelaunch junk", "agent: working");
        st.resolve(t0, &s, None);

        s.leave_alt();
        assert_eq!(st.resolve(t0, &s, None).source, PreviewSource::Title);

        // A later advance changes the revision (and drops the title) but
        // leaves the floor untouched: nothing visible moved.
        s.clear_title();
        assert_eq!(st.resolve(t0, &s, None).source, PreviewSource::Title);

        st.finalize(&s, None);
        let p = st.resolve(t0, &s, None).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.frozen),
            ("agent: working", PreviewSource::Title, true),
            "control-only chunks must not defeat the carve-out"
        );
    }

    /// When one read contains 1049l and subsequent primary-screen output, the
    /// exit snapshot excludes that output and finalization freezes it.
    #[test]
    fn finalize_freezes_coalesced_output_after_teardown() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut emu = Emulator::new(24, 80, 100);
        emu.process(b"prelaunch junk\r\n");
        emu.process(b"\x1b[?1049h\x1b]0;working\x07app body");
        assert_eq!(
            st.resolve(t0, &emu, None).source,
            PreviewSource::Title,
            "premise: the title rendered under the alt screen"
        );

        // Teardown and the final line arrive in one read.
        emu.process(b"\x1b[?1049ldone\r\n");
        assert_eq!(
            emu.alt_leave_floor(),
            Some("prelaunch junk"),
            "premise: the snapshot is the restore, not the successor line"
        );
        st.finalize(&emu, None);
        let p = st.resolve(t0, &emu, None).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.frozen),
            ("done", PreviewSource::Floor, true)
        );
    }

    /// A resize between teardown and finalization re-snapshots an unchanged
    /// restored floor, so the held title remains eligible to freeze.
    #[test]
    fn finalize_holds_across_a_resize_after_teardown() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut emu = Emulator::new(24, 40, 100);
        emu.process(b"prelaunch junk that will wrap\r\n");
        emu.process(b"\x1b[?1049h\x1b]0;working\x07app body");
        assert_eq!(st.resolve(t0, &emu, None).source, PreviewSource::Title);

        emu.process(b"\x1b[?1049l");
        let before = emu.live_floor();
        emu.resize(24, 20);
        assert_ne!(
            emu.live_floor(),
            before,
            "premise: the reflow moved the floor"
        );
        st.finalize(&emu, None);
        let p = st.resolve(t0, &emu, None).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.frozen),
            ("working", PreviewSource::Title, true),
            "a reflow is not post-teardown output"
        );
    }

    /// A resize after primary output preserves the mismatch with the
    /// alternate-screen exit snapshot, so finalization freezes the output.
    #[test]
    fn finalize_freezes_output_across_a_resize_after_teardown() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut emu = Emulator::new(24, 40, 100);
        emu.process(b"prelaunch junk that will wrap\r\n");
        emu.process(b"\x1b[?1049h\x1b]0;working\x07app body");
        assert_eq!(st.resolve(t0, &emu, None).source, PreviewSource::Title);

        emu.process(b"\x1b[?1049l");
        emu.process(b"done\r\n");
        emu.resize(24, 20);
        st.finalize(&emu, None);
        let p = st.resolve(t0, &emu, None).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.frozen),
            ("done", PreviewSource::Floor, true),
            "real post-teardown output must survive the resize"
        );
    }

    /// Death on the alt screen is not a teardown: the final alt screen is
    /// authoritative and freezes as-is, catching a last-moment title change.
    #[test]
    fn finalize_on_the_alt_screen_freezes_the_final_cascade() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::alt_titled("shell", "step 1");
        st.resolve(t0, &s, None);

        s.set_title("step 2: done");
        st.finalize(&s, None);
        let p = st.resolve(t0, &s, None).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.frozen),
            ("step 2: done", PreviewSource::Title, true)
        );
    }

    /// Finalization replaces a retained primary title with the visible floor;
    /// the retained title does not clear when the child exits.
    #[test]
    fn finalize_demotes_a_primary_title_to_the_floor() {
        let t0 = Instant::now();
        let mut st = PreviewState::new();
        let mut s = FakeScreen::primary("\u{2570}\u{2500} idle box \u{2500}\u{256f}");
        s.set_primary_title("\u{3c0} \u{2819} fix parser");
        let p = st.resolve(t0, &s, Some(&OmpSummary)).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.working),
            ("fix parser", PreviewSource::Title, true),
            "premise: the title tier renders while the task lives"
        );

        st.finalize(&s, Some(&OmpSummary));
        let p = st.resolve(t0, &s, Some(&OmpSummary)).clone();
        assert_eq!(
            (p.text.as_str(), p.source, p.frozen),
            (
                "\u{2570}\u{2500} idle box \u{2500}\u{256f}",
                PreviewSource::Floor,
                true
            )
        );
    }

    /// Floor previews remove leading layout indentation.
    #[test]
    fn floor_preview_trims_leading_indentation() {
        let mut st = PreviewState::new();
        let t0 = Instant::now();
        let s = FakeScreen::primary("  gpt-5.6-sol high · fleetcom · 89.9K used");
        let p = st.resolve(t0, &s, None).clone();
        assert_eq!(
            (p.text.as_str(), p.source),
            (
                "gpt-5.6-sol high · fleetcom · 89.9K used",
                PreviewSource::Floor
            )
        );
    }
}
