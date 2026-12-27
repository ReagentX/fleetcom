use std::time::Instant;

use super::*;
use crate::{
    emulator::Emulator,
    harness::select,
    preview::{MARKER, PreviewState, ScreenFacts, SummaryAdapter},
    protocol::PreviewSource,
    testutil::CORPUS_LINES,
};

/// Ten braille spinner frames used in codex terminal titles.
const BRAILLE_FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

use crate::testutil::rows as rs;

/// Place status rows above a 120-column Claude input box.
fn claude_screen<S: AsRef<str>>(above: &[S]) -> Vec<String> {
    let sep = "─".repeat(120);
    let mut rows: Vec<String> = above.iter().map(|s| s.as_ref().to_string()).collect();
    rows.extend([sep.clone(), "❯".to_string(), sep]);
    rows
}

/// Append Grok's three-row input box, including its model label, to `above`.
fn grok_screen<S: AsRef<str>>(above: &[S]) -> Vec<String> {
    let mut rows: Vec<String> = above.iter().map(|s| s.as_ref().to_string()).collect();
    rows.push("  ╭──────────────────────╮".to_string());
    rows.push("  │ ❯                    │".to_string());
    rows.push("  ╰── Grok 4.5 (xhigh) · always-approve ─╯".to_string());
    rows
}

/// A resolved preview's observable fields: text, source, rule, working.
type Resolved = (String, PreviewSource, Option<&'static str>, bool);

/// Resolve a corpus fixture at the corpus row count and `cols` columns;
/// return its text, source, rule, and working flag.
fn corpus(bytes: &[u8], adapter: &dyn SummaryAdapter, cols: u16) -> Resolved {
    let mut emu = Emulator::new(CORPUS_LINES as u16, cols, 2000);
    emu.process(bytes);
    let mut st = PreviewState::new();
    let p = st.resolve(Instant::now(), &emu, Some(adapter));
    (p.text.clone(), p.source, p.rule, p.working)
}

/// Use the rule table to build expected anchor tuples, including each rule's working
/// classification.
fn anchor(text: &str, rule: &'static str) -> Resolved {
    let working = rule_reports_working(rule)
        .unwrap_or_else(|| panic!("{rule}: classify the rule id in rule_reports_working"));
    (text.to_string(), PreviewSource::Anchor, Some(rule), working)
}

/// Expected alternate-screen marker preview.
fn marker() -> Resolved {
    (MARKER.to_string(), PreviewSource::Marker, None, false)
}

/// Expected floor-preview tuple.
fn floor(text: &str) -> Resolved {
    (text.to_string(), PreviewSource::Floor, None, false)
}

/// Expected title-preview tuple.
fn titled(text: &str, working: bool) -> Resolved {
    (text.to_string(), PreviewSource::Title, None, working)
}

/// Selection is a basename match on the first word only: arguments and a
/// path are tolerated, since this is display only, but env prefixes and
/// shell syntax glued to the word select nothing.
#[test]
fn select_matches_first_word_basenames_only() {
    for cmd in [
        "claude",
        "claude --model opus",
        "/usr/local/bin/claude --resume abc",
        "codex resume 'not-checked-here'",
        "grok",
        "agy",
    ] {
        assert!(select(cmd).is_some(), "{cmd:?} must select an adapter");
    }
    for cmd in ["vim", "FOO=bar claude", "claude|tee log", "codex; ls", ""] {
        assert!(select(cmd).is_none(), "{cmd:?} must select nothing");
    }
}

/// Each program word routes to its own CLI's matchers: the selected
/// adapter fires that CLI's rule on that CLI's screen shape.
#[test]
fn select_routes_to_the_matching_adapter() {
    // Assert the literal count to detect missing routing coverage for the registered
    // adapters.
    assert_eq!(
        crate::harness::AGENTS.len(),
        5,
        "route the new adapter's screen here"
    );
    let claude = claude_screen(&["✻ Hashing… (6s · ↓ 87 tokens)"]);
    assert_eq!(
        select("claude").unwrap().live_preview(&claude).unwrap().1,
        "claude:spinner"
    );
    let codex = rs(&[
        "• Working (2s • esc to interrupt)",
        "",
        "› Write tests",
        "",
        "  gpt-5.6-sol high · 0 in · 0 out",
    ]);
    assert_eq!(
        select("codex").unwrap().live_preview(&codex).unwrap().1,
        "codex:working"
    );
    let grok = grok_screen(&[
        "    ⠼ Sleep 5 seconds then echo ok… 1.5s   2.8s ⇣14.2k [↓][stop]",
        "",
    ]);
    assert_eq!(
        select("grok").unwrap().live_preview(&grok).unwrap().1,
        "grok:spinner"
    );
    // omp routes to a title-only adapter: its 18.8.7 working screen anchors
    // nothing, and its state arrives through the title.
    let omp = select("omp").unwrap();
    let working = rs(&[
        "  ⎋ List files in current directory",
        " ⠇ 4s > ◒ Nemotron 3 Ultra (free) > 🗑 …/work ▶─1.0%───╎┃─────1M─",
        "╰─",
    ]);
    assert_eq!(omp.live_preview(&working), None);
    assert_eq!(
        omp.normalize_title("π ⠇ List files in current directory"),
        Some((
            "List files in current directory".to_string(),
            RuleState::Working
        ))
    );
    let agy = agy_screen(&["⣷ Running command..."], &[">"], &[AGY_FOOTER]);
    assert_eq!(
        select("agy").unwrap().live_preview(&agy).unwrap().1,
        "agy:spinner"
    );
}

/// Preserve the spinner phrase and omit the elapsed/token parenthetical. Do not
/// substitute text from above the spinner.
#[test]
fn claude_spinner_reads_below_tool_rows() {
    // Rows below the input box are outside the status scan.
    let mut spin = claude_screen(&["✻ Hashing… (6s · ↓ 87 tokens)"]);
    spin.push("  status".to_string());
    assert_eq!(
        ClaudeSummary.live_preview(&spin),
        Some(("Hashing…".to_string(), "claude:spinner"))
    );

    // Cover both blink phases of `⏺` before `<description> · 2s`, as observed during
    // a tool call in claude 2.1.337. Place the spinner below the tool rows and a tip
    // attachment below the spinner.
    for head in ["⏺ ", "  "] {
        let tool = claude_screen(&[
            "❯ Use the Bash tool to run exactly: sleep 12 && echo hi".to_string(),
            format!("{head}Waiting 12 seconds, then printing hi · 2s"),
            "  ⎿  $ sleep 12 && echo hi (3s)".to_string(),
            "     (ctrl+b to run in background)".to_string(),
            "✽ Envisioning… (5s · ↓ 91 tokens)".to_string(),
            "  ⎿  Tip: Set COLORTERM=truecolor for richer colors".to_string(),
        ]);
        assert_eq!(
            ClaudeSummary.live_preview(&tool),
            Some(("Envisioning…".to_string(), "claude:spinner")),
            "{head:?}"
        );
    }

    // Never read a `⏺`-headed ellipsis row above the spinner: no status row was
    // observed there in claude 2.1.337.
    let above = claude_screen(&[
        "⏺ Running 1 shell command…",
        "",
        "· Hashing… (3s · ↓ 52 tokens)",
    ]);
    assert_eq!(
        ClaudeSummary.live_preview(&above),
        Some(("Hashing…".to_string(), "claude:spinner"))
    );
}

/// Task-derived spinner phrases may contain spaces, parentheses, and digits; keep
/// everything through the first ellipsis during extraction.
#[test]
fn claude_spinner_extracts_task_derived_phrases() {
    let s = claude_screen(&[
        "✳ Overseeing phase 4 (adapters)… (54s · almost done thinking with high effort)",
    ]);
    assert_eq!(
        ClaudeSummary.live_preview(&s),
        Some((
            "Overseeing phase 4 (adapters)… · almost done thinking with high effort".to_string(),
            "claude:spinner"
        ))
    );
}

/// Parenthetical segments: recognized ticker shapes are dropped and
/// unknown segments are preserved. A bare row is unchanged.
#[test]
fn claude_parenthetical_keeps_slow_segments_and_drops_tickers() {
    let spin = |row: &str| ClaudeSummary.live_preview(&claude_screen(&[row]));
    assert_eq!(
        spin("✻ Envisioning… (1m 8s · ↓ 2.1k tokens · thinking with high effort)"),
        Some((
            "Envisioning… · thinking with high effort".to_string(),
            "claude:spinner"
        ))
    );
    for ticker in [
        "6s",
        "1m 8s",
        "2h 3m",
        "8.7s",
        "↓ 87 tokens",
        "↑ 1.2k tokens",
        "↓ 2.1k",
        "2.1k tokens",
        "esc to interrupt",
    ] {
        assert_eq!(
            spin(&format!("✻ Hashing… ({ticker})")),
            Some(("Hashing…".to_string(), "claude:spinner")),
            "{ticker:?} must drop"
        );
        assert_eq!(
            spin(&format!("✻ Hashing… ({ticker} · thinking)")),
            Some(("Hashing… · thinking".to_string(), "claude:spinner")),
            "{ticker:?} must drop beside a kept segment"
        );
    }
    assert_eq!(
        spin("✽ Concocting…"),
        Some(("Concocting…".to_string(), "claude:spinner")),
        "a row with no parenthetical is unchanged"
    );
}

/// Return waiting rows verbatim; reject malformed skeletons.
#[test]
fn claude_waiting_family_matches_the_skeleton() {
    let spin = |row: &str| ClaudeSummary.live_preview(&claude_screen(&[row]));
    for row in [
        "✻ Waiting for 1 background agent to finish",
        "· Waiting for 1 background agent to finish",
        "✻ Waiting for 3 background agents to finish",
        "✻ Waiting for 1 dynamic workflow to finish",
        "✽ Waiting for 3 dynamic workflows to finish",
        "✻ Waiting for 2 tasks to finish",
    ] {
        let want = row.chars().skip(2).collect::<String>();
        assert_eq!(spin(row), Some((want, "claude:waiting")), "{row:?}");
    }

    // Reject missing digits, more than three subject words, a foreign
    // suffix, or a missing subject.
    for row in [
        "✻ Waiting patiently",
        "· Waiting for review comments to land",
        "✻ Waiting for some agents to finish",
        "✻ Waiting for 2 very long noun phrases here to finish",
        "✻ Waiting for 2 agents to start",
        "✻ Waiting for 3 to finish",
    ] {
        assert_eq!(spin(row), None, "{row:?}");
    }
}

/// Normalize every recognized frame to the same bare title text. Classify the resting
/// family as idle and quadrant frames as working; reject braille frames (an older
/// claude's animation), unsupported shapes, and empty payloads.
#[test]
fn claude_title_frames_canonicalize_to_constant_text() {
    for frame in CLAUDE_SPINNER {
        assert_eq!(
            ClaudeSummary.normalize_title(&format!("{frame} Claude Code")),
            Some(("Claude Code".to_string(), RuleState::Other)),
            "{frame:?}"
        );
    }
    // 2.1.296 names the session once the first turn starts, with the frame still `✳`.
    assert_eq!(
        ClaudeSummary.normalize_title("✳ Directory listing with ls -la"),
        Some((
            "Directory listing with ls -la".to_string(),
            RuleState::Other
        ))
    );

    // Normalize every working frame to the same title and state.
    for frame in '\u{25D0}'..='\u{25D3}' {
        assert_eq!(
            ClaudeSummary.normalize_title(&format!("{frame} Run sleep command")),
            Some(("Run sleep command".to_string(), RuleState::Working)),
            "{frame:?}: quadrant frames must render one string and report working"
        );
    }

    // Braille frames are the 2.1.209 title animation, which 2.1.296 no longer
    // emits: refuse rather than guess a state.
    for frame in BRAILLE_FRAMES.iter().chain(['⠐'].iter()) {
        assert_eq!(
            ClaudeSummary
                .normalize_title(&format!("{frame} Review fleetcom preview design document")),
            None,
            "{frame:?}"
        );
    }

    assert_eq!(ClaudeSummary.normalize_title("zellij: main"), None);
    assert_eq!(ClaudeSummary.normalize_title("✻"), None, "frame alone");
    assert_eq!(
        ClaudeSummary.normalize_title("\u{273b} "),
        None,
        "a frame with no text refuses rather than rendering a blank"
    );
}

/// Cascade-level: with the claude adapter installed and no anchor on
/// the screen, a frame-led title renders stripped to its text under the
/// Title tier; without an adapter it renders verbatim.
#[test]
fn title_tier_renders_the_normalized_title() {
    let mut emu = Emulator::new(24, 80, 100);
    emu.process(b"\x1b[?1049h\x1b]0;\xe2\x9c\xa2 Claude Code\x07conversation body");
    let mut st = PreviewState::new();
    let p = st
        .resolve(Instant::now(), &emu, Some(&ClaudeSummary))
        .clone();
    assert_eq!(
        (p.text.as_str(), p.source, p.rule, p.working),
        ("Claude Code", PreviewSource::Title, None, false)
    );

    let mut st = PreviewState::new();
    let p = st.resolve(Instant::now(), &emu, None).clone();
    assert_eq!(
        (p.text.as_str(), p.source, p.working),
        ("✢ Claude Code", PreviewSource::Title, false),
        "no adapter: verbatim"
    );

    // Give quadrant frames the same bare text and working flag as other spinner frames.
    let mut quadrant = Emulator::new(24, 80, 100);
    quadrant.process(
        b"\x1b[?1049h\x1b]0;\xe2\x97\x90 Run sleep command for 25 seconds\x07conversation body",
    );
    let mut st = PreviewState::new();
    let p = st
        .resolve(Instant::now(), &quadrant, Some(&ClaudeSummary))
        .clone();
    assert_eq!(
        (p.text.as_str(), p.source, p.rule, p.working),
        (
            "Run sleep command for 25 seconds",
            PreviewSource::Title,
            None,
            true
        )
    );
}

/// A column-0 row in the chrome window that is not spinner-shaped aborts:
/// a wrapped status tail and body text touching the chrome both refuse.
#[test]
fn claude_aborts_on_foreign_column_zero_rows() {
    let wrapped = claude_screen(&["✻ Hashing… (6s · ↓ 87 to", "kens)"]);
    assert_eq!(ClaudeSummary.live_preview(&wrapped), None);

    // A menu quoted in the body, reaching the window with the input box
    // intact, refuses rather than synthesizing approval.
    let menu = claude_screen(&["❯ 1. Yes", "  2. No"]);
    assert_eq!(ClaudeSummary.live_preview(&menu), None);
}

/// The status scan crosses bounded indented gaps but stops at body prose.
#[test]
fn claude_scan_crosses_task_list_gaps_within_the_window() {
    let behind_gap = |status: &str, gap: usize| {
        let mut rows = vec![status.to_string()];
        rows.push("  ⎿  ✔ Phase 0: verify facts".to_string());
        rows.extend((1..gap).map(|i| format!("     ◼ Phase {i}: generic step")));
        ClaudeSummary.live_preview(&claude_screen(&rows))
    };
    for gap in [4, 15] {
        assert_eq!(
            behind_gap(
                "✢ Running phase 1 (dashboard UI)… (4m 20s · ↓ 17.1k tokens)",
                gap
            ),
            Some((
                "Running phase 1 (dashboard UI)…".to_string(),
                "claude:spinner"
            )),
            "gap of {gap} indented rows"
        );
    }
    for gap in [16, 17, 24] {
        assert_eq!(
            behind_gap(
                "✢ Running phase 1 (dashboard UI)… (4m 20s · ↓ 17.1k tokens)",
                gap
            ),
            None,
            "gap of {gap} indented rows must exhaust the window"
        );
    }

    // Waiting rows use the same bounded scan.
    assert_eq!(
        behind_gap("✻ Waiting for 2 background agents to finish", 5),
        Some((
            "Waiting for 2 background agents to finish".to_string(),
            "claude:waiting"
        ))
    );

    // Column-0 body prose invalidates the status structure.
    let prose = claude_screen(&[
        "✢ Running phase 1 (dashboard UI)… (4m 20s · ↓ 17.1k tokens)",
        "⏺ The phase list below is queued, not running.",
        "  ⎿  ✔ Phase 0: verify facts",
        "     ◼ Phase 1: dashboard polish",
    ]);
    assert_eq!(ClaudeSummary.live_preview(&prose), None);
}

/// Blank rows do not consume the nonblank-row window.
#[test]
fn claude_blank_rows_do_not_consume_the_window() {
    // Nineteen blank rows separate the waiting row from the input box.
    let mut rows = vec!["✻ Waiting for 1 dynamic workflow to finish".to_string()];
    rows.extend(std::iter::repeat_n(String::new(), 19));
    assert_eq!(
        ClaudeSummary.live_preview(&claude_screen(&rows)),
        Some((
            "Waiting for 1 dynamic workflow to finish".to_string(),
            "claude:waiting"
        ))
    );

    // Fifteen indented rows plus the spinner fill the 16-row window;
    // interleaved blank rows do not affect the count.
    let mut rows = vec!["✢ Running phase 1 (dashboard UI)… (4m 20s)".to_string()];
    for i in 0..15 {
        rows.push(String::new());
        rows.push(format!("     ◼ Phase {i}: generic step"));
    }
    assert_eq!(
        ClaudeSummary.live_preview(&claude_screen(&rows)),
        Some((
            "Running phase 1 (dashboard UI)…".to_string(),
            "claude:spinner"
        ))
    );

    // Sixteen indented rows plus the spinner exceed the window.
    let mut rows = vec!["✢ Running phase 1 (dashboard UI)… (4m 20s)".to_string()];
    for i in 0..16 {
        rows.push(String::new());
        rows.push(format!("     ◼ Phase {i}: generic step"));
    }
    assert_eq!(ClaudeSummary.live_preview(&claude_screen(&rows)), None);

    // An intervening column-0 prose row still aborts the scan.
    let prose = claude_screen(&[
        "✻ Hashing… (6s · ↓ 87 tokens)",
        "",
        "",
        "⏺ The workflow report lands below.",
        "",
        "",
    ]);
    assert_eq!(ClaudeSummary.live_preview(&prose), None);
}

/// The approval menu synthesizes its label only with the input box gone,
/// and requires the `2.` sibling below the selector.
#[test]
fn claude_approval_requires_the_dialog_shape() {
    let dialog = rs(&[
        " Do you want to create word.txt?",
        " ❯ 1. Yes",
        "   2. Yes, allow all edits during this session (shift+tab)",
        "   3. No",
        "",
        " Esc to cancel · Tab to amend",
    ]);
    assert_eq!(
        ClaudeSummary.live_preview(&dialog),
        Some(("awaiting approval".to_string(), "claude:approval-menu"))
    );

    let lone = rs(&[" ❯ 1. Yes", "", " Esc to cancel"]);
    assert_eq!(ClaudeSummary.live_preview(&lone), None);
}

/// The welcome-header label accepts complete and ellipsis forms but rejects a
/// partial effort value. The model row is the one after `Claude Code v`; no
/// header within the first four rows means no label.
#[test]
fn claude_label_reads_the_logo_header() {
    let header = |model_row: &str| {
        rs(&[
            "",
            " ▐▛███▛█   Claude Code v2.1.296",
            model_row,
            " ▝▝   ▝▝   ~/Projects/fixture-sources · /rc",
        ])
    };
    for (model_row, want) in [
        (
            "▝▜██████▀  Fable 5.1 with high effort · Claude Max",
            Some("Fable 5.1 (high)"),
        ),
        // Parentheses in the model name do not change the output shape.
        (
            "▝▜██████▀  Opus 5 (1M context) with high effort · Claude Max",
            Some("Opus 5 (1M context) (high)"),
        ),
        // At a narrow width the CLI truncates the row with its own ellipsis.
        (
            "▝▜██████▀  Opus 5 (1M context) with high…",
            Some("Opus 5 (1M context) (high)"),
        ),
        // Partial and empty effort values are invalid.
        ("▝▜██████▀  Opus 5 (1M context) with hi…", None),
        ("▝▜██████▀  Opus 5 (1M context) with …", None),
        // Neither accepted suffix is present.
        ("▝▜██████▀  Some Model with high", None),
    ] {
        assert_eq!(
            ClaudeSummary.model_label(&header(model_row)),
            want.map(str::to_string),
            "{model_row:?}"
        );
    }

    // The model row is the one directly after the version row.
    let gapped = rs(&[
        " ▐▛███▛█   Claude Code v2.1.296",
        "",
        "▝▜██████▀  Fable 5.1 with high effort · Claude Max",
    ]);
    assert_eq!(ClaudeSummary.model_label(&gapped), None);

    // A header below the fourth row is body text, not the header.
    let scrolled = rs(&[
        "",
        "",
        "",
        "",
        " ▐▛███▛█   Claude Code v2.1.296",
        "▝▜██████▀  Fable 5.1 with high effort · Claude Max",
    ]);
    assert_eq!(ClaudeSummary.model_label(&scrolled), None);

    // The 2.1.215 welcome box is gone; its grammar is not read.
    let boxed = rs(&[
        "╭─── Claude Code v2.1.215 ─────────────────────╮",
        "│ Fable 5 with high effort · Claude Max ·  │ notes │",
        "╰──────────────────────────────────────────────╯",
    ]);
    assert_eq!(ClaudeSummary.model_label(&boxed), None);
    assert_eq!(ClaudeSummary.model_label(&rs(&["no header here"])), None);
}

/// Working-row normalization: parenthetical dropped (unclosed included),
/// `/`-hint suffixes dropped, slow suffixes kept, with the CLI's own
/// ellipsis when truncated.
#[test]
fn codex_working_normalization() {
    let tail = [
        "",
        "› Write tests for @filename",
        "",
        "  gpt-5.6-sol high · 0 in · 0 out",
    ];
    let full = "• Working (7s • esc to interrupt) · 1 background terminal running · /ps to view · /stop to close";
    for (row, want) in [
        (full, "Working · 1 background terminal running"),
        ("• Working (2s • esc to interrupt)", "Working"),
        ("• Working (7s • esc to…", "Working"),
        (
            "• Working (7s • esc to interrupt) · 1 background termi…",
            "Working · 1 background termi…",
        ),
    ] {
        let mut rows = vec![row];
        rows.extend(tail);
        assert_eq!(
            CodexSummary.live_preview(&rs(&rows)),
            Some((want.to_string(), "codex:working")),
            "{row:?}"
        );
    }
}

/// The label reads either status-line shape that puts the model first: a
/// `{…} in · {…} out` tail or a `model-with-reasoning` head. A row carrying
/// neither yields no label.
#[test]
fn codex_label_reads_either_status_line_shape() {
    let label = |row: &str| CodexSummary.model_label(&rs(&["›", "", row]));
    for (row, want) in [
        // Model-with-reasoning rows.
        (
            "  gpt-5.6-sol default · /tmp/project",
            "gpt-5.6-sol default",
        ),
        ("  gpt-5.4 high · feature-branch", "gpt-5.4 high"),
        (
            "  gpt-5.4 xhigh fast · Context 100% left · /tmp/project",
            "gpt-5.4 xhigh fast",
        ),
        // The in/out tail still qualifies a row on its own, including one
        // whose model item carries no effort word.
        ("  gpt-5.6-sol high · 0 in · 0 out", "gpt-5.6-sol high"),
        ("  gpt-5.6-sol · 28.2K in · 78 out", "gpt-5.6-sol"),
        (
            "  gpt-5.6-sol high · 5.26K used · 28.2K in · 78 out",
            "gpt-5.6-sol high",
        ),
    ] {
        assert_eq!(label(row), Some(want.to_string()), "{row:?}");
    }

    for row in [
        // `status_line = ["current-dir", "model"]`: naming the directory as
        // the model is worse than naming nothing.
        "  /tmp/project · gpt-5.6-sol",
        // An effort word outside the first item does not qualify the row.
        "  /tmp/project · gpt-5.4 high",
        // The plain `model` item, with no effort word to structure it.
        "  gpt-5.6-sol · /tmp/project",
        // Prose ending in an effort word.
        "  I'll use medium effort · /tmp/project",
        // The effort word with no model before it.
        "  high · /tmp/project",
        // `none` is outside the accepted effort vocabulary.
        "  gpt-5.6-sol none · /tmp/project",
    ] {
        assert_eq!(label(row), None, "{row:?}");
    }

    // Indentation distinguishes status lines from composers and reply bullets
    // with the same text shape.
    assert_eq!(CodexSummary.model_label(&rs(&["› ultra mode"])), None);
    assert_eq!(
        CodexSummary.model_label(&rs(&["›", "", "gpt-5.6-sol high · 0 in · 0 out"])),
        None,
        "an unindented row is not the status line, whichever shape it takes"
    );
}

#[test]
fn codex_label_separates_right_aligned_warning_badges() {
    let label = |row: &str| CodexSummary.model_label(&rs(&["›", "", row]));
    for badge in [
        "⚠ 1 warning · f2 to view",
        "⚠ 12 warnings · ctrl+w to view",
        "⚠ 2 warnings · ctrl+x w to view",
        "⚠ 1 warning · /warnings to view",
        "⚠ 1 · f2",
        "⚠ 2 · shift+←",
        "⚠ 4 · alt+w",
        "⚠ 5 · ctrl+x ctrl+w",
        "⚠ 6 · /warnings",
        // `⌥` is glued to its key.
        "⚠ 3 · ⌥w",
        "⚠ 2 warnings · ⌥w to view",
        "⚠ 1 warning · ctrl+shift+⌥f24 to view",
        "⚠ 5 · ctrl+x ⌥w",
        // The `+` key itself.
        "⚠ 1 · ⌥+",
        "⚠ 1 · fwd del",
        "⚠ 1 · ctrl+x ctrl+fwd del",
        "⚠ 1",
        "⚠ 12",
    ] {
        for (footer, want) in [
            ("gpt-5.4 high", "gpt-5.4 high"),
            ("gpt-5.4 xhigh fast", "gpt-5.4 xhigh fast"),
            ("gpt-5.4 high · /tmp/project", "gpt-5.4 high"),
            ("gpt-5.4 · 28.2K in · 78 out", "gpt-5.4"),
            ("gpt-5.4 high · 5.26K used · 0 in · 0 out", "gpt-5.4 high"),
        ] {
            for padding in ["  ", "                "] {
                let row = format!("  {footer}{padding}{badge}");
                assert_eq!(label(&row), Some(want.to_string()), "{row:?}");
            }
        }
    }
}

#[test]
fn codex_label_rejects_warning_prose_and_incomplete_footers() {
    let label = |row: &str| CodexSummary.model_label(&rs(&["›", "", row]));
    for row in [
        "  gpt-5.4 high  ⚠",
        "  gpt-5.4 high  ⚠ check your configuration",
        "  gpt-5.4 high  ⚠ 1 warning · read documentation to view",
        "  gpt-5.4 high  ⚠ 1 · read documentation",
        "  gpt-5.4 high  ⚠ 1 warning · f2",
        "  gpt-5.4 high  ⚠ 1 warning",
        "  gpt-5.4 high  ⚠ 1 warnings · f2 to view",
        "  gpt-5.4 high  ⚠ 2 warning · f2 to view",
        "  gpt-5.4 high  ⚠ 0",
        "  gpt-5.4 high  ⚠ 01",
        "  gpt-5.4 high  ⚠ -1",
        "  gpt-5.4 high  ⚠ 1 ·",
        "  gpt-5.4 high  ⚠ 1 · f2 extra words",
        "  gpt-5.4 high  ⚠ 1 · f25",
        // Require a key immediately after `⌥`, with no space or repeated modifier.
        "  gpt-5.4 high  ⚠ 1 · ⌥",
        "  gpt-5.4 high  ⚠ 1 · ⌥ w",
        "  gpt-5.4 high  ⚠ 1 warning · ⌥ to view",
        "  gpt-5.4 high  ⚠ 1 warning · ⌥ w to view",
        "  gpt-5.4 high  ⚠ 1 · ⌥⌥w",
        "  gpt-5.4 high  ⚠ 1 warning · f2 to vie…",
        "  gpt-5.4 high ⚠ 1 warning · f2 to view",
        "  gpt-5.4 high⚠ 1",
        "  /tmp/project · gpt-5.4 high  ⚠ 1",
        "gpt-5.4 high  ⚠ 1",
        "  gpt-5.4  ⚠ 1",
        "  gpt-5.4 none  ⚠ 1",
        "  gpt-5.4 very high fast  ⚠ 1",
        "  gpt-5.4 h…  ⚠ 1",
        "  gpt-5.4 high fa…  ⚠ 1",
        "  gpt-5.4… high  ⚠ 1",
        "  gpt-5.4 high...  ⚠ 1",
        "  gpt-5.4 · 0 in · 0 ou…  ⚠ 1",
        "  gpt-5.4… · 0 in · 0 out  ⚠ 1",
    ] {
        assert_eq!(label(row), None, "{row:?}");
    }

    let mut rows = rs(&["  gpt-5.4 high  ⚠ 1"]);
    rows.extend(rs(&["one", "two", "three", "four", "five", "six"]));
    assert_eq!(CodexSummary.model_label(&rows), None);
}

/// The 0.174.0 title grammar is `[frame ]summary | cwd`: keep the summary,
/// drop the cwd, classify a spinner frame as working, and render every frame to the
/// same string. Return `None` for the bare cwd. Normalize both blocked phases to
/// the same text and classify the agent as awaiting the user.
#[test]
fn codex_title_grammar_yields_the_summary() {
    let t = |title: &str| CodexSummary.normalize_title(title);
    let named = Some(("Count to twenty slowly".to_string(), RuleState::Working));
    let idle = Some(("Count to twenty slowly".to_string(), RuleState::Other));

    // The four title forms of a first turn, in order.
    assert_eq!(t("codex-work"), None, "the cwd basename is not a summary");
    assert_eq!(
        t("⠙ codex-work"),
        Some(("codex-work".to_string(), RuleState::Working)),
        "before the session is named, the frame heads the bare cwd"
    );
    assert_eq!(t("⠙ Count to twenty slowly | codex-work"), named);
    assert_eq!(t("Count to twenty slowly | codex-work"), idle);

    for frame in BRAILLE_FRAMES {
        assert_eq!(
            t(&format!("{frame} Count to twenty slowly | codex-work")),
            named,
            "{frame:?}"
        );
        assert_eq!(
            t(&format!("{frame} fleetcom")),
            Some(("fleetcom".to_string(), RuleState::Working)),
            "{frame:?}: a frame-led title without a cwd is all summary"
        );
    }

    // The cwd is split off at the last ` | `; any earlier ` | ` is part of the summary.
    assert_eq!(
        t("⠙ Fix a | b | codex-work"),
        Some(("Fix a | b".to_string(), RuleState::Working))
    );

    // Both blink phases are rendered as the `[ ! ]` phase, with and without a cwd.
    for title in [
        "[ . ] Action Required | fleetcom",
        "[ ! ] Action Required | fleetcom",
        "[ . ] Action Required",
    ] {
        assert_eq!(
            t(title),
            Some(("[ ! ] Action Required".to_string(), RuleState::AwaitsUser)),
            "{title:?}"
        );
    }
    assert_eq!(
        t("[ . ] Action Required | Count to twenty slowly | codex-work"),
        Some((
            "[ ! ] Action Required | Count to twenty slowly".to_string(),
            RuleState::AwaitsUser
        )),
        "the named session's blocked title"
    );

    // No match for foreign, frame-only, empty-summary, and empty titles.
    assert_eq!(t("zellij: main"), None);
    assert_eq!(t("⠹"), None, "frame alone");
    assert_eq!(t("⠹ "), None, "frame with an empty rest");
    assert_eq!(t(" | codex-work"), None, "empty summary");
    assert_eq!(t("⠹  | codex-work"), None, "empty summary behind a frame");
    assert_eq!(t(""), None, "empty title");
}

/// The status row anchors on its parenthetical, not on a literal verb. The
/// activity glyph is optional and accepts both painted forms; the interrupt
/// key is unconstrained.
#[test]
fn codex_status_anchors_on_the_interrupt_parenthetical() {
    let probe = |row: &str| CodexSummary.live_preview(&rs(&[row, "", "›"]));
    for row in [
        "• Working (0s • esc to interrupt)",
        // The blink's off frame.
        "◦ Working (0s • esc to interrupt)",
        // Animations off: the glyph and its space are omitted.
        "Working (0s • esc to interrupt)",
        // The interrupt key is remappable.
        "• Working (0s • f12 to interrupt)",
    ] {
        assert_eq!(
            probe(row),
            Some(("Working".to_string(), "codex:working")),
            "{row:?}"
        );
    }

    // Accepted compact-duration shapes, from seconds through hours.
    for elapsed in [
        "0s",
        "59s",
        "1m 00s",
        "59m 59s",
        "1h 00m 00s",
        "25h 02m 03s",
    ] {
        assert_eq!(
            probe(&format!("• Working ({elapsed} • esc to interrupt)")),
            Some(("Working".to_string(), "codex:working")),
            "{elapsed:?}"
        );
    }

    // Any alphanumeric header can precede the fixed parenthetical.
    for header in [
        "Investigating rendering code",
        "Reviewing approval request",
        "Reviewing 2 approval requests",
        "Waiting for background terminal",
        "Booting MCP server: my-server",
        // The header carries parentheses of its own: `(1/3)` is not a
        // counter, so the anchor is the parenthetical after it.
        "Starting MCP servers (1/3): a, b, c",
        "Setting up sandbox...",
        "Reconnecting... 1/5",
    ] {
        assert_eq!(
            probe(&format!("{header} (7s • esc to interrupt)")),
            Some((header.to_string(), "codex:working")),
            "{header:?}"
        );
    }

    // A non-default header carries its suffix through the same rules
    // `codex_working_normalization` pins row by row for `Working`.
    assert_eq!(
        probe(
            "• Reviewing 2 approval requests (7s • esc to interrupt) · 1 background terminal running · /ps to view"
        ),
        Some((
            "Reviewing 2 approval requests · 1 background terminal running".to_string(),
            "codex:working"
        ))
    );
}

/// Status-shaped rows whose counter is malformed refuse: the parenthetical
/// carries the whole anchor, because the header left of it is unconstrained.
#[test]
fn codex_status_rejects_malformed_counters() {
    let probe = |row: &str| CodexSummary.live_preview(&rs(&[row, "", "›"]));
    for row in [
        "• Working (soon • esc to interrupt)",
        // Fractional seconds are not accepted.
        "• Working (9.9s • esc to interrupt)",
        // The counter ends at the seconds field.
        "• Working (1m • esc to interrupt)",
        "• Working (0sx • esc to interrupt)",
        // Units descend h → m → s.
        "• Working (2m 1h • esc to interrupt)",
        // No space before the paren, an empty header, and a header that
        // does not open alphanumeric.
        "• Working(0s • esc to interrupt)",
        "• (0s • esc to interrupt)",
        "• → Working (0s • esc to interrupt)",
    ] {
        assert_eq!(probe(row), None, "{row:?}");
    }
}

/// A finished turn's last reply bullet occupies the status row's slot, so
/// conversation prose that ends in a duration must not read as live status.
/// The whole interrupt parenthetical is the anchor; the counter alone is a
/// shape agents write in sentences.
#[test]
fn codex_status_refuses_conversation_prose() {
    let probe = |row: &str| CodexSummary.live_preview(&rs(&[row, "", "›"]));
    for row in [
        // A duration parenthetical, and nothing to say it is a counter.
        "• Build finished (3m 20s)",
        // A space after the seconds field is not the hint separator.
        "• Benchmarks improved (12s → 8s)",
        // ` • ` alone is reachable in prose; the hint text is not.
        "• Fixed the timeout (5s • retry logic)",
        // An unclosed parenthetical requires a terminal ellipsis.
        "• Timed the suite (12s • 4 shards",
    ] {
        assert_eq!(probe(row), None, "{row:?}");
    }

    // A bare counter is ambiguous with conversation prose.
    assert_eq!(probe("• Working (12s)"), None);
}

/// Every accepted composer glyph pins the adapter. The glyph stands alone or
/// heads a space; glued text does not qualify.
#[test]
fn codex_composer_accepts_every_prompt_glyph() {
    let status = "• Working (3s • esc to interrupt)";
    for glyph in CODEX_PROMPT {
        for composer in [glyph.to_string(), format!("{glyph} Write tests")] {
            assert_eq!(
                CodexSummary.live_preview(&rs(&[status, "", &composer])),
                Some(("Working".to_string(), "codex:working")),
                "{composer:?}"
            );
        }
        assert_eq!(
            CodexSummary.live_preview(&rs(&[status, "", &format!("{glyph}Write tests")])),
            None,
            "{glyph:?} glued to text is not the composer"
        );
    }
}

/// Queued-message blocks sit between the status row and the composer.
/// Their heads are walked past and their items never count against the
/// window. No other column-0 head receives that exemption.
#[test]
fn codex_status_walks_past_queued_message_blocks() {
    let walks = |head: &str| {
        let mut rows = vec![
            "• Working (0s • esc to interrupt)".to_string(),
            String::new(),
            head.to_string(),
        ];
        rows.extend((0..24).map(|i| format!("  ↳ Hello, world! {i}")));
        rows.extend([String::new(), "› ".to_string()]);
        CodexSummary.live_preview(&rows)
    };
    let working = Some(("Working".to_string(), "codex:working"));
    for head in CODEX_QUEUED_HEADS {
        assert_eq!(walks(head), working, "{head:?}");
    }

    // Prefix matching admits an affordance appended to the queued head.
    assert_eq!(
        walks(
            "• Messages to be submitted after next tool call (press esc to interrupt and send immediately)"
        ),
        working,
        "the suffixed head at a width that does not wrap"
    );

    // A near-miss head is a foreign column-0 row and aborts the scan.
    let foreign = rs(&[
        "• Working (0s • esc to interrupt)",
        "",
        "• Queued thoughts",
        "  ↳ one",
        "",
        "› ",
    ]);
    assert_eq!(CodexSummary.live_preview(&foreign), None);

    // Outside a queued block, indented rows still bound the scan.
    let deep = |gap: usize| {
        let mut rows = vec!["• Working (0s • esc to interrupt)".to_string()];
        rows.extend((0..gap).map(|i| format!("  └ line {i}")));
        rows.push("› ".to_string());
        CodexSummary.live_preview(&rows)
    };
    assert_eq!(
        deep(10),
        Some(("Working".to_string(), "codex:working")),
        "ten indented rows fill the window"
    );
    assert_eq!(deep(11), None, "eleven exhaust it");
}

/// Place `above` over the 0.174.0 chrome: composer, status line, and footer. Use
/// `fence`-column rules for the layout with unanswered colour queries, or 0 for the
/// blank rows around the filled background box.
fn codex_chrome(above: &[&str], fence: usize) -> Vec<String> {
    let fence = "─".repeat(fence);
    let mut rows = rs(above);
    rows.extend([
        fence.clone(),
        "› Ask Codex to do anything".to_string(),
        fence,
        "  GPT-6.1-Sol high · 7.25K used · 20.6K in · 5 out".to_string(),
        "  ← for agents · ? for shortcuts".to_string(),
    ]);
    rows
}

/// Extract the same status with or without composer rules, at any rule width.
/// Read the model label below the bottom rule.
#[test]
fn codex_status_reads_through_the_composer_rules() {
    let working = |text: &str| Some((text.to_string(), "codex:working"));
    let cases: [(&[&str], _); 6] = [
        (
            &[
                "• Working (6s • esc to interrupt) · 1 background terminal running · /ps to view · /stop to close",
                "",
            ],
            working("Working · 1 background terminal running"),
        ),
        (
            &["◦ Working (0s • esc to interrupt)", ""],
            working("Working"),
        ),
        (
            &[
                "• Working (8s • esc to interrupt) · 1 background terminal running · /ps to view · /stop to close",
                "",
                "• Queued follow-up inputs",
                "  ↳ Then reply ok.",
                "    ⇧← edit last queued message",
                "",
            ],
            working("Working · 1 background terminal running"),
        ),
        (
            &["• ok", "", "  Worked for 1s • 6:40 PM", ""],
            Some(("Worked for 1s".to_string(), "codex:worked")),
        ),
        (
            &["• Ran sleep 5 && echo ok", "  └ ok", ""],
            Some(("Ran sleep 5 && echo ok".to_string(), "codex:ran")),
        ),
        (
            &["  /review - review any changes and find issues", ""],
            None,
        ),
    ];
    for (above, want) in cases {
        // Cover 39 columns, below `is_rule_row`'s minimum, and 0 for the unruled layout.
        for fence in [120, 39, 1, 0] {
            let rows = codex_chrome(above, fence);
            assert_eq!(CodexSummary.live_preview(&rows), want, "{above:?} {fence}");
            assert_eq!(
                CodexSummary.model_label(&rows).as_deref(),
                Some("GPT-6.1-Sol high"),
                "{above:?} {fence}"
            );
        }
    }

    // Exclude the column-0 rule from the indentation window.
    let mut deep = vec!["• Working (0s • esc to interrupt)"];
    deep.extend(["  └ line"; 10]);
    assert_eq!(
        CodexSummary.live_preview(&codex_chrome(&deep, 120)),
        working("Working")
    );
}

/// Exempt only one column-0 rule directly above the composer. Stop at any other
/// column-0 rule: a second rule, a rule separated from the composer by a blank row,
/// or a labeled separator.
#[test]
fn codex_status_exempts_only_the_composer_top_rule() {
    let rule = "─".repeat(120);
    let status = "• Working (0s • esc to interrupt)";
    for (what, between) in [
        ("two rules", vec![rule.clone(), rule.clone()]),
        (
            "blank before the composer",
            vec![rule.clone(), String::new()],
        ),
        (
            "labeled",
            vec![format!("─ Worked for 1m 05s {}", "─".repeat(100))],
        ),
    ] {
        let mut rows = rs(&[status, ""]);
        rows.extend(between);
        rows.push("› Ask Codex to do anything".to_string());
        assert_eq!(CodexSummary.live_preview(&rows), None, "{what}");
    }
}

/// `• Ran` extracts through its indented attachment, but never through a
/// foreign column-0 row: scrollback `• Ran` rows from prior turns sit
/// behind reply bullets and separators, and skipping those would
/// resurface stale work.
#[test]
fn codex_ran_stops_at_foreign_rows() {
    let transient = rs(&[
        "• Ran sleep 5 && echo ok",
        "  └ ok",
        "",
        "› ",
        "",
        "  gpt-5.6-sol high · 1 in · 2 out",
    ]);
    assert_eq!(
        CodexSummary.live_preview(&transient),
        Some(("Ran sleep 5 && echo ok".to_string(), "codex:ran"))
    );

    let sep = "─".repeat(120);
    let behind_reply = rs(&[
        "• Ran sleep 5 && echo ok",
        "  └ ok",
        "",
        &sep,
        "",
        "• ok",
        "",
        "› ",
        "",
        "  gpt-5.6-sol high · 1 in · 2 out",
    ]);
    assert_eq!(CodexSummary.live_preview(&behind_reply), None);
}

/// The completion row `Worked for {duration} • {time}` is indented, so it is
/// read before the indentation skip and cut before the clock time. Without
/// the ` • ` it is prose and skipped like any attachment; behind a reply
/// bullet or beyond the indentation window it is stale.
#[test]
fn codex_worked_row_ends_the_turn() {
    let tail = [
        "",
        "› Ask Codex to do anything",
        "",
        "  GPT-6-Luna max · 12.8K used · 20.7K in · 5 out",
    ];
    let probe = |above: &[&str]| {
        let mut rows = above.to_vec();
        rows.extend(tail);
        CodexSummary.live_preview(&rs(&rows))
    };
    let worked = Some(("Worked for 1s".to_string(), "codex:worked"));
    assert_eq!(probe(&["• ok", "", "  Worked for 1s • 4:19 PM"]), worked);
    assert_eq!(
        probe(&["  Worked for 1m 05s • 4:19 PM"]),
        Some(("Worked for 1m 05s".to_string(), "codex:worked"))
    );
    for row in [
        "  Worked for 1s",
        "  Worked for  • 4:19 PM",
        "  Worked for 1s •4:19 PM",
    ] {
        assert_eq!(probe(&["• ok", "", row]), None, "{row:?}");
    }
    assert_eq!(
        probe(&["  Worked for 1s • 4:19 PM", "", "• ok"]),
        None,
        "a prior turn's completion row sits behind the reply bullet"
    );

    let mut deep = vec!["  Worked for 1s • 4:19 PM"];
    deep.extend(["  └ output"; 10]);
    assert_eq!(
        probe(&deep),
        worked,
        "ten indented rows are within the window"
    );
    deep.push("  └ output");
    assert_eq!(probe(&deep), None, "eleven exhaust it");
}

/// A hint row may follow the composer without a status line. The anchor
/// still fires, without a model prefix.
#[test]
fn codex_hint_row_layout_anchors_without_a_status_line() {
    let hinted = rs(&[
        "• Running cargo test --test daemon_env",
        "",
        "",
        "• Working (10m 26s • esc to interrupt)",
        "",
        "›",
        "",
        "  tab to queue message",
    ]);
    assert_eq!(
        CodexSummary.live_preview(&hinted),
        Some(("Working".to_string(), "codex:working"))
    );
    assert_eq!(CodexSummary.model_label(&hinted), None);
}

/// The approval modal replaces composer and status line with a numbered
/// menu; the selector row plus a numbered sibling synthesizes the
/// label, wherever the selection sits.
#[test]
fn codex_approval_modal_synthesizes_on_any_selection() {
    let on_first = rs(&[
        "  Would you like to run the following command?",
        "",
        "  $ cargo test --test daemon_env",
        "",
        "› 1. Yes, proceed (y)",
        "  2. Yes, and don't ask again for commands that start with `cargo test` (p)",
        "  3. No, and tell Codex what to do differently (esc)",
        "",
        "  Press enter to confirm or esc to cancel",
    ]);
    assert_eq!(
        CodexSummary.live_preview(&on_first),
        Some(("awaiting approval".to_string(), "codex:approval-menu"))
    );

    let on_second = rs(&[
        "  1. Yes, proceed (y)",
        "› 2. Yes, and don't ask again (p)",
        "  3. No (esc)",
        "",
        "  Press enter to confirm or esc to cancel",
    ]);
    assert_eq!(
        CodexSummary.live_preview(&on_second),
        Some(("awaiting approval".to_string(), "codex:approval-menu"))
    );

    let on_last = rs(&[
        "  1. Yes, proceed (y)",
        "  2. Yes, and don't ask again (p)",
        "› 3. No (esc)",
        "",
        "  Press enter to confirm or esc to cancel",
    ]);
    assert_eq!(
        CodexSummary.live_preview(&on_last),
        Some(("awaiting approval".to_string(), "codex:approval-menu"))
    );
    for glyph in CODEX_PROMPT {
        let mut quoted = on_last.clone();
        quoted.push(glyph.to_string());
        assert_eq!(CodexSummary.live_preview(&quoted), None, "{glyph}");
    }
}

/// A menu quoted in the conversation always has the live composer
/// somewhere below it; the composer's presence suppresses the modal
/// match, and the quote is a foreign row to the status scan: no
/// anchor, floor tier.
#[test]
fn codex_quoted_menu_with_a_live_composer_is_not_a_modal() {
    // Every prompt glyph suppresses: the modal selector is always `›`
    // whatever the composer renders, so a `»` or `!` composer below a
    // quoted menu is still a live composer and still disqualifies it.
    for glyph in CODEX_PROMPT {
        let quoted = rs(&[
            "• I found these options in the doc:",
            "",
            "› 1. Yes, proceed (y)",
            "  2. No, cancel (esc)",
            "",
            &glyph.to_string(),
            "",
            "  gpt-5.6-sol high · 0 in · 0 out",
        ]);
        assert_eq!(CodexSummary.live_preview(&quoted), None, "{glyph}");
    }
}

/// Without any composer row (codex exited; its resume hint owns the
/// floor) the whole pin fails.
#[test]
fn codex_requires_the_composer_pin() {
    let exited = rs(&[
        "• Ran sleep 5 && echo ok",
        "",
        "Token usage: total=14,353 input=14,063",
        "To continue this session, run codex resume 0199-fake",
    ]);
    assert_eq!(CodexSummary.live_preview(&exited), None);
    assert_eq!(CodexSummary.model_label(&exited), None);
}

/// Spinner label cut at its `…`; the completion row kept verbatim,
/// longer durations included; free text above the box is refused. The Tasks
/// panel is skipped: the probe is the one row above its header.
#[test]
fn grok_status_shapes() {
    let probe = |status: &str| GrokSummary.live_preview(&grok_screen(&[status, ""]));
    assert_eq!(
        probe("    ⠼ Sleep 5 seconds then echo ok… 1.5s   2.8s ⇣14.2k [↓][stop]"),
        Some(("Sleep 5 seconds then echo ok…".to_string(), "grok:spinner"))
    );
    assert_eq!(
        probe("    ⠋ Thinking… 0.2s"),
        Some(("Thinking…".to_string(), "grok:spinner"))
    );
    assert_eq!(
        probe("     Worked for 8.7s"),
        Some(("Worked for 8.7s".to_string(), "grok:worked"))
    );
    assert_eq!(
        probe("     Worked for 1m 24s"),
        Some(("Worked for 1m 24s".to_string(), "grok:worked"))
    );
    assert_eq!(probe("     Worked for a while"), None);
    assert_eq!(
        probe("  Coming from Codex? Resume your session from 7m ago using ctrl+u"),
        None
    );

    // The Tasks panel of a backgrounded command: the probe is the one row
    // above its header, whatever that row is.
    let panel = |above: &str| {
        GrokSummary.live_preview(&grok_screen(&[
            above,
            "",
            "   ▾ Tasks 2",
            "   ⸬ Run Sleep for 40 seconds                             0s",
            "   ⁙ Run cargo build                                      3s",
            "",
        ]))
    };
    assert_eq!(
        panel("   ⠹ Waiting for response… 0.1s             9.5s ⇣19.2k [stop]"),
        Some(("Waiting for response…".to_string(), "grok:spinner"))
    );
    assert_eq!(panel("     Done."), None);
    // A header-shaped row with a blank row below it is not a panel; a header
    // with trailing text is not a header.
    for (rows, want) in [
        (
            vec![
                "    ⠋ Thinking… 0.2s",
                "",
                "   ▾ Tasks 1",
                "",
                "     Done.",
                "",
            ],
            None,
        ),
        (
            vec![
                "    ⠋ Thinking… 0.2s",
                "",
                "   ▾ Tasks 1 pending",
                "     Done.",
                "",
            ],
            None,
        ),
        (
            vec!["    ⠋ Thinking… 0.2s", "", "   ▾ Tasks 1", "     Done.", ""],
            Some(("Thinking…".to_string(), "grok:spinner")),
        ),
    ] {
        assert_eq!(
            GrokSummary.live_preview(&grok_screen(&rows)),
            want,
            "{rows:?}"
        );
    }

    assert_eq!(
        GrokSummary.model_label(&grok_screen(&["    ⠋ Thinking… 0.2s", ""])),
        Some("Grok 4.5 (xhigh)".to_string())
    );
    // No label from a plain border.
    let plain = rs(&["    ⠋ Thinking… 0.2s", "", "╭────╮", "│ ❯  │", "╰────╯"]);
    assert_eq!(GrokSummary.model_label(&plain), None);
}

/// Check each observed ` - `-joined title form from grok 1.0.104. Expect the session
/// name for idle titles, the first status segment with its frame removed and `working`
/// set for active titles, and the blocked status for all three blocked forms. Require
/// `None` for bare `grok` and titles without the suffix.
#[test]
fn grok_title_segments_decode_state_and_status() {
    let t = |title: &str| GrokSummary.normalize_title(title);

    assert_eq!(
        t("Run ls -la list directory file names - grok"),
        Some((
            "Run ls -la list directory file names".to_string(),
            RuleState::Other
        ))
    );

    // Exercise every working frame with and without a session name; expect the
    // same normalized title for both forms.
    for frame in BRAILLE_FRAMES {
        assert_eq!(
            t(&format!("{frame} - Waiting for response… - grok")),
            Some(("Waiting for response…".to_string(), RuleState::Working)),
            "{frame:?}"
        );
        assert_eq!(
            t(&format!(
                "{frame} - Thinking - Run ls -la list directory file names - grok"
            )),
            Some(("Thinking".to_string(), RuleState::Working)),
            "{frame:?}"
        );
    }
    // Treat statuses without grok's trailing `…`, including `Not responding`,
    // as ordinary working states.
    assert_eq!(
        t("⠼ - Running: verbose|clap|arg\\( - Add verbose flag to main.rs - grok"),
        Some((
            "Running: verbose|clap|arg\\(".to_string(),
            RuleState::Working
        ))
    );
    assert_eq!(
        t("⠋ - Not responding - grok"),
        Some(("Not responding".to_string(), RuleState::Working))
    );
    // For statuses containing ` - `, keep only the first segment.
    assert_eq!(
        t("⠙ - Running: Edit a - b.rs - Add verbose flag to main.rs - grok"),
        Some(("Running: Edit a".to_string(), RuleState::Working))
    );

    // Identify permission prompts by the prefix; identify plan approval and
    // questions from their status strings, with and without the session name. Mark
    // blocked agents as not working, even with a spinner frame in the title.
    for title in [
        "⚠ Action required - ⠙ - Running Write `/Users/fixture/Project… - grok",
        "⚠ Action required - ⠙ - Running Write `/Users/fixture/Project… - Create a.txt containing the word hi - grok",
        "⚠ Action required - grok",
        "⠹ - Running Plan: Exit - grok",
        "⠹ - Running Plan: Exit - Create hello.txt containing hi - grok",
        "⠼ - Waiting for answers: Do you prefer red or blue?… - grok",
        "⠼ - Waiting for answers: Do you prefer red or blue?… - Create a.txt containing the word hi - grok",
    ] {
        assert_eq!(
            t(title),
            Some((AWAITING_APPROVAL.to_string(), RuleState::AwaitsUser)),
            "{title:?}"
        );
    }
    // Preserve the working classification for statuses around those prompts.
    for (title, status) in [
        (
            "⠋ - Waiting for response… - Create a.txt containing the word hi - grok",
            "Waiting for response…",
        ),
        (
            "⠋ - Preparing question… - Create a.txt containing the word hi - grok",
            "Preparing question…",
        ),
        (
            "⠋ - Preparing exit_plan_mode (2)… - Create hello.txt containing hi - grok",
            "Preparing exit_plan_mode (2)…",
        ),
        (
            "⠋ - Running Write `/Users/fixture/Project… - Create a.txt containing the word hi - grok",
            "Running Write `/Users/fixture/Project…",
        ),
    ] {
        assert_eq!(
            t(title),
            Some((status.to_string(), RuleState::Working)),
            "{title:?}"
        );
    }

    // Return `None` for bare, foreign, suffix-less, and empty-status titles.
    // On the alternate screen, use that result to display the captured title.
    for title in [
        "grok",
        "⠋ - Thinking",
        "⠋ -  - grok",
        "π > fix the parser",
        "",
    ] {
        assert_eq!(t(title), None, "{title:?}");
    }
}

/// Verify that omp titles strip idle and disabled-state prefixes, remove working
/// frames while setting `working`, map `!` to the blocked status, and reject
/// unsupported shapes.
#[test]
fn omp_title_separators_decode_state_and_label() {
    assert_eq!(
        OmpSummary.normalize_title("π > Fix the flaky test"),
        Some(("Fix the flaky test".to_string(), RuleState::Other))
    );

    // Normalize every frame of omp 19.4.5's default spinner to the same title and flag.
    for frame in ['⠙', '⠸', '⢰', '⣠', '⣄', '⡆', '⠇', '⠋'] {
        assert_eq!(
            OmpSummary.normalize_title(&format!("π {frame} Fix the flaky test")),
            Some(("Fix the flaky test".to_string(), RuleState::Working)),
            "{frame:?}"
        );
    }

    // `!` is the blocked state, with or without a label: a blocked omp reads
    // like a blocked claude, codex, or grok.
    for title in ["π ! List files in current directory", "π !"] {
        assert_eq!(
            OmpSummary.normalize_title(title),
            Some((AWAITING_APPROVAL.to_string(), RuleState::AwaitsUser)),
            "{title:?}"
        );
    }

    // The disabled-state form yields its label.
    assert_eq!(
        OmpSummary.normalize_title("π: Fix the flaky test"),
        Some(("Fix the flaky test".to_string(), RuleState::Other))
    );

    // Require `None` for empty idle or disabled labels, frames without labels, and
    // unsupported shapes.
    for title in [
        "π",
        "π >",
        "π: ",
        "π ⠴",
        "π >> quoted",
        "custom extension title",
        "zellij: main",
        "",
    ] {
        assert_eq!(OmpSummary.normalize_title(title), None, "{title:?}");
    }
}

/// agy's footer at rest on a 120-column terminal, right side flush with the edge.
const AGY_FOOTER: &str = "? for shortcuts                                                                               auto · Gemini Helium · low";

/// Place `above` over a 120-column agy composer holding `draft`, with `below` under it.
fn agy_screen(above: &[&str], draft: &[&str], below: &[&str]) -> Vec<String> {
    let rule = "─".repeat(120);
    rs(&[above, &[&rule], draft, &[&rule], below].concat())
}

/// The expected result for an agy status row.
fn agy_spinner(text: &str) -> Option<(String, &'static str)> {
    Some((text.to_string(), "agy:spinner"))
}

/// The expected result for an agy composer without a status row.
fn agy_idle() -> Option<(String, &'static str)> {
    Some(("Antigravity CLI".to_string(), "agy:idle"))
}

/// Remove the frame and an elapsed counter after `...`; keep all other text, including
/// the `...` of a cut and a counter-shaped word before it. Refuse a row without the
/// final `...`, without words, or with anything else after the `...`.
#[test]
fn agy_status_rows_lose_only_the_frame_and_counter() {
    let status = |row: &str| AgySummary.live_preview(&agy_screen(&[row], &[">"], &[AGY_FOOTER]));
    for (row, want) in [
        ("⣷ Running command...", "Running command..."),
        ("⣯ Running command... 1s", "Running command..."),
        ("⣯ Running command... 59s", "Running command..."),
        ("⣯ Running command... 75s", "Running command..."),
        ("⣯ Running command... 1m 5s", "Running command..."),
        ("⣯ Running command... 1h2m3s", "Running command..."),
        ("⣽ Delegating...", "Delegating..."),
        (
            "⣻ Recalculating the total, overshooting the upper constraint ... 3s",
            "Recalculating the total, overshooting the upper constraint ...",
        ),
        (
            "⣻ Waiting... 4s left, then retrying...",
            "Waiting... 4s left, then retrying...",
        ),
        ("⣻ Sleeping for 4s...", "Sleeping for 4s..."),
        ("⣻ `cargo test` is next... 2s", "`cargo test` is next..."),
    ] {
        assert_eq!(status(row), agy_spinner(want), "{row:?}");
    }
    for row in [
        "⣷ Running command",
        "⣷ Running command 4s",
        "⣷ Running command… 4s",
        "⣷ Running command... 4 files",
        "⣷ Running command... s",
        "⣷ Running command...4s",
        "⣷ ...",
        "⣷ ... 4s",
        "⣷",
        "⣷Running command...",
        "● Running command...",
        "Running command...",
        // Indented: reply text, not the status row.
        "  ⣷ Running command...",
    ] {
        assert_eq!(status(row), agy_idle(), "{row:?}");
    }
}

/// Read the status row through blank, tip and queued rows at any queue depth. Stop at
/// the first other row, whether at column 0 or indented.
#[test]
fn agy_status_scan_stops_at_the_first_foreign_row() {
    let status = |below: &[&str]| {
        let above = [&["⣷ Running command... 2s"], below].concat();
        AgySummary.live_preview(&agy_screen(&above, &[">"], &[AGY_FOOTER]))
    };
    let queue = ["▸ and another"; 20];
    for below in [
        &[][..],
        &[""],
        &["└ Tip: Use /model to switch between available models."],
        &[
            "└ Tip: Use /model.",
            "▸ one",
            "▸ two (alt+m to send immediately)",
        ],
        &["", "▸ one", ""],
        &queue,
    ] {
        assert_eq!(
            status(below),
            agy_spinner("Running command..."),
            "{below:?}"
        );
    }
    for foreign in [
        "● Ran (sleep 3) (ctrl+o to expand)",
        "○ Running (sleep 3) (ctrl+o to expand)",
        "  Reply text while it streams.",
        "└Tip",
        "▸one",
        "> quoted",
        "Command",
        "────────",
    ] {
        assert_eq!(status(&[foreign]), agy_idle(), "{foreign:?}");
        assert_eq!(
            status(&["└ Tip: Use /model.", foreign, "▸ one"]),
            agy_idle(),
            "{foreign:?} between chrome rows"
        );
    }
}

/// Match the composer at any width and with any draft; refuse unequal, indented or
/// decorated rules and rows that are no draft.
#[test]
fn agy_composer_is_a_draft_between_equal_rules() {
    let spin = "⣷ Running command... 2s";
    let between = |top: &str, draft: &[&str], bottom: &str| {
        let rows = [&[spin, top], draft, &[bottom, "esc to cancel"]].concat();
        AgySummary.live_preview(&rs(&rows))
    };
    let want = agy_spinner("Running command...");
    for width in [1, 20, 38, 39, 40, 80, 200] {
        let rule = "─".repeat(width);
        assert_eq!(between(&rule, &[">"], &rule), want, "{width} columns");
    }

    let rule = "─".repeat(120);
    let quoted_rule = format!("  {}", "─".repeat(118));
    for draft in [
        &["> x"][..],
        &["> line one", "  line two", "", "  line four"],
        &["> 1. Yes", "  2. No"],
        &["> ⣷ Generating...", "  ⣷ Generating..."],
        &["> a rule:", &quoted_rule],
    ] {
        assert_eq!(between(&rule, draft, &rule), want, "{draft:?}");
    }
    for draft in [
        &[][..],
        &[""],
        &["", ">"],
        &[" >"],
        &[">x"],
        &["❯"],
        &["text"],
        &["> x", "● Ran (ls)"],
        &["> x", "> y"],
    ] {
        assert_eq!(between(&rule, draft, &rule), None, "{draft:?}");
    }

    let short = "─".repeat(60);
    let indented = format!(" {}", "─".repeat(119));
    let labeled = format!("{} x", "─".repeat(118));
    for (top, bottom) in [
        (&short, &rule),
        (&rule, &short),
        (&indented, &indented),
        (&labeled, &labeled),
    ] {
        assert_eq!(between(top, &[">"], bottom), None, "{top:?} {bottom:?}");
    }
    assert_eq!(AgySummary.live_preview(&[]), None);
    assert_eq!(AgySummary.live_preview(&rs(&[spin, &rule, ">"])), None);
}

/// Accept only the footer and the subagent panel below the composer. An open dialog is
/// painted there while the composer is still on the screen.
#[test]
fn agy_composer_refuses_foreign_rows_below() {
    let below =
        |rows: &[&str]| AgySummary.live_preview(&agy_screen(&["⣷ Delegating... 2s"], &[">"], rows));
    let rule = "─".repeat(120);
    let agent = "  ● Agent(self: Sleep Worker) · Gemini Helium  Sleep for 5 seconds · 2s";
    for rows in [
        // The footer is blank with a draft at 38 columns.
        &[][..],
        &["", ""],
        &[AGY_FOOTER, "", ""],
        &["~/example  main  42%"],
        &[agent, &rule, AGY_FOOTER],
        &[agent, agent, &rule, AGY_FOOTER, ""],
        &[agent, &rule],
    ] {
        assert_eq!(below(rows), agy_spinner("Delegating..."), "{rows:?}");
    }
    let short = "─".repeat(60);
    for rows in [
        &["Switch Model", "", "  Search:", "", AGY_FOOTER][..],
        &["Switch Model", &rule, AGY_FOOTER],
        &[agent, AGY_FOOTER],
        &[agent, &short, AGY_FOOTER],
        &[agent, &rule, "Switch Model", "", AGY_FOOTER],
        &["> a prompt"],
    ] {
        assert_eq!(below(rows), None, "{rows:?}");
    }
}

/// Never take two prompt echoes for the composer. Around a reply without tool rows, an
/// echo's rule, its `> prompt` and the indented reply end at the next echo's rule.
#[test]
fn agy_prompt_echoes_are_not_the_composer() {
    let echo = "─".repeat(60);
    let turns = [
        "⣷ Generating...",
        &echo,
        "> Write a story about a kite",
        "",
        "  Maya carried it to the bluff.",
        "",
        &echo,
        "> Now run ls",
    ];
    assert_eq!(AgySummary.live_preview(&rs(&turns)), None, "echoes alone");

    let approval = [
        "",
        "● Ran (ls) (ctrl+o to expand)",
        "",
        "Run this command?",
        "> 1. Yes, run command",
        "  2. No, cancel",
        "",
        "esc to cancel                             Gemini Helium · low",
    ];
    let blocked = rs(&[&turns[..], &approval].concat());
    assert_eq!(AgySummary.live_preview(&blocked), None, "approval below");

    // Prefer the composer to the echoes above it.
    let live = agy_screen(&turns, &[">"], &[AGY_FOOTER]);
    assert_eq!(AgySummary.live_preview(&live), agy_idle(), "composer below");
}

/// Read the model and effort from the right side of the last painted row, with and
/// without a mode, a left hint and later segments.
#[test]
fn agy_label_reads_the_right_side_of_the_footer() {
    let label = |row: &str| AgySummary.model_label(&rs(&["  reply", "", row, "", ""]));
    let gap = " ".repeat(40);
    for left in [
        "",
        "? for shortcuts",
        "esc to cancel",
        "  Press up to edit queued messages",
    ] {
        for right in [
            "auto · Gemini Helium · low",
            "Gemini Helium · low",
            "Gemini Helium · low · ⚑ 1 needs you · alt+[ agents",
            "auto · Gemini Helium · low · 1 subagent · /agents",
            // Use the first effort word.
            "plan · Gemini Helium · low · high",
        ] {
            let row = format!("{left}{gap}{right}");
            let want = Some("Gemini Helium (low)".to_string());
            assert_eq!(label(&row), want, "{row:?}");
        }
    }
    for effort in ["none", "low", "medium", "high", "xhigh", "max"] {
        assert_eq!(
            label(&format!("esc to cancel  Gemini Neon · {effort}")),
            Some(format!("Gemini Neon ({effort})"))
        );
    }

    for row in [
        // Narrow widths: only the left side is painted.
        "? for shortcuts",
        "esc to cancel",
        // Truncated right sides.
        "esc to cancel        auto · Gemini Helium",
        "esc to cancel        auto · Gemini Helium · l",
        "esc to cancel        auto · Gemini Helium · lo...",
        // No model segment before the effort word.
        "esc to cancel        low · Gemini Helium",
        "esc to cancel         · low",
        // Custom status lines.
        "~/example · main · 42% context",
        "~/example  main  low",
        "Gemini Helium · low",
        // An effort word that is not a whole segment.
        "esc to cancel        Set the effort · low effort is enough",
        // Effort words in prose, without a right side.
        "  Pick one of none · low · medium",
        "Pick one of none · low · medium",
        // A left hint one space from the right side.
        "  Press up to edit queued messages Gemini Helium · low",
        "",
    ] {
        assert_eq!(label(row), None, "{row:?}");
    }

    // Read neither the header nor a footer above the last painted row.
    assert_eq!(label("    ▀▀▀▀▀▀▀▀      Gemini Helium (Low)"), None);
    assert_eq!(
        AgySummary.model_label(&rs(&[AGY_FOOTER, "Goodbye"])),
        None,
        "stale footer"
    );
}

// ------------------------------------------------------- corpus replay --

/// Each offset is a cumulative PTY byte checkpoint, not a standalone repaint.
fn codex_0158_checkpoint(bytes: &[u8], offset: usize, alternate: bool) -> Vec<String> {
    let mut emu = crate::testutil::corpus_emulator();
    emu.process(&bytes[..offset]);
    assert_eq!(emu.alternate_screen(), alternate);
    emu.live_rows()
}

#[test]
fn corpus_codex_0158_working_queue_and_completed_turns() {
    let bytes = include_bytes!("../../tests/corpus/codex_0158_preview/0.158.0-inline.bin");
    for (state, offset) in [11311, 14478, 16558, 17253].into_iter().enumerate() {
        let rows = codex_0158_checkpoint(bytes, offset, false);
        let has = |text: &str| rows.iter().any(|row| row == text);
        let queued = state == 1;
        let draft = state == 2;
        assert_eq!(has("• Queued follow-up inputs"), queued);
        assert_eq!(has("  ↳ Queued phase zero message"), queued);
        assert_eq!(has("    shift+← edit last queued message"), queued);
        assert_eq!(has("› Queued phase zero message"), draft);
        assert_eq!(has("› Ask Codex to do anything"), !draft);
        assert_eq!(
            has("• PHASE0 COMPLETE. Deterministic local response."),
            state == 3
        );
        assert_eq!(
            CodexSummary.live_preview(&rows),
            (state != 3).then(|| ("Working".to_string(), "codex:working")),
            "checkpoint {offset}"
        );
    }
}

#[test]
fn corpus_codex_0158_warning_footer_prefixes_working_preview() {
    let bytes = include_bytes!("../../tests/corpus/codex_0158_preview/0.158.0-inline.bin");
    let offset = 11311;
    let rows = codex_0158_checkpoint(bytes, offset, false);
    assert_eq!(
        CodexSummary.model_label(&rows),
        Some("phase0-fixture-model default".to_string())
    );
    assert_eq!(
        corpus(&bytes[..offset], &CodexSummary, 120),
        anchor("phase0-fixture-model default · Working", "codex:working")
    );
}

#[test]
fn corpus_codex_0158_command_approvals() {
    let bytes =
        include_bytes!("../../tests/corpus/codex_0158_preview/0.158.0-fullscreen-approval.bin");
    let offset = 12967;
    let rows = codex_0158_checkpoint(bytes, offset, true);
    for text in [
        "  Would you like to run the following command?",
        "  $ printf 'PHASE0 APPROVAL\\n'",
        "› 1. Yes, proceed (y)",
        "  3. No, and tell Codex what to do differently (esc)",
    ] {
        assert!(rows.iter().any(|row| row == text), "{text}");
    }
    assert_eq!(
        corpus(&bytes[..offset], &CodexSummary, 120),
        anchor("awaiting approval", "codex:approval-menu")
    );
}

#[test]
fn corpus_codex_0158_stdin_requires_a_second_approval() {
    let bytes =
        include_bytes!("../../tests/corpus/codex_0158_preview/0.158.0-fullscreen-stdin.bin");
    let (command, input) = (13496, 17417);
    let rows = codex_0158_checkpoint(bytes, command, true);
    assert!(
        rows.iter()
            .any(|row| row == "  Would you like to run the following command?")
    );
    assert_eq!(
        CodexSummary.live_preview(&rows),
        Some(("awaiting approval".to_string(), "codex:approval-menu"))
    );
    let rows = codex_0158_checkpoint(bytes, input, true);
    let has = |text: &str| rows.iter().any(|row| row == text);
    assert!(
        rows.iter()
            .any(|row| row.starts_with("✔ You approved codex to run read line;"))
    );
    assert!(
        rows.iter()
            .any(|row| row.starts_with("  Would you like to send input to terminal "))
    );
    assert!(has("  Input: \"fixture\\n\""));
    // The turn is blocked on the second menu: no reply, no delivered input.
    assert!(!has("• PHASE0 COMPLETE. Deterministic local response."));
    assert!(!has("    PHASE0 INPUT: fixture"));
    assert_eq!(
        corpus(&bytes[..input], &CodexSummary, 120),
        anchor("awaiting approval", "codex:approval-menu")
    );
}

/// Positive per-state fixtures at capture geometry (40×120): exact
/// normalized text and provenance, with the matcher id for Anchor cases.
#[test]
fn corpus_positive_states_resolve_exactly() {
    struct Case(
        &'static str,
        &'static [u8],
        &'static dyn SummaryAdapter,
        &'static str,
        &'static str,
    );
    let cases = [
        Case(
            "preview_claude_working",
            include_bytes!("../../tests/corpus/preview_claude_working.bin"),
            &ClaudeSummary,
            "Fable 5.1 (high) · Moonwalking…",
            "claude:spinner",
        ),
        Case(
            "preview_claude_working_tool",
            include_bytes!("../../tests/corpus/preview_claude_working_tool.bin"),
            &ClaudeSummary,
            "Fable 5.1 (high) · Hashing…",
            "claude:spinner",
        ),
        Case(
            "preview_claude_working_agent",
            include_bytes!("../../tests/corpus/preview_claude_working_agent.bin"),
            &ClaudeSummary,
            // Read neither the `⏺ Agent(…)` row nor its `⎿` attachment above the
            // spinner; exclude the roster below the box from the scan.
            "Fable 5.1 (high) · Hashing…",
            "claude:spinner",
        ),
        Case(
            "preview_claude_approval",
            include_bytes!("../../tests/corpus/preview_claude_approval.bin"),
            &ClaudeSummary,
            "Fable 5.1 (high) · awaiting approval",
            "claude:approval-menu",
        ),
        Case(
            "preview_claude_tasklist",
            include_bytes!("../../tests/corpus/preview_claude_tasklist.bin"),
            &ClaudeSummary,
            // Without the welcome header, the preview has no model prefix.
            "Running phase 1 (dashboard UI)…",
            "claude:spinner",
        ),
        Case(
            "preview_codex_working",
            include_bytes!("../../tests/corpus/preview_codex_working.bin"),
            &CodexSummary,
            // Read through the composer's top rule.
            "GPT-6.1-Sol high · Working · 1 background terminal running",
            "codex:working",
        ),
        Case(
            "preview_codex_ran",
            include_bytes!("../../tests/corpus/preview_codex_ran.bin"),
            &CodexSummary,
            "gpt-5.6-sol high · Ran sleep 5 && echo ok",
            "codex:ran",
        ),
        Case(
            "preview_codex_queued",
            include_bytes!("../../tests/corpus/preview_codex_queued.bin"),
            &CodexSummary,
            // The status row is read through the queued-inputs block below it.
            "GPT-6.1-Sol high · Working · 1 background terminal running",
            "codex:working",
        ),
        Case(
            "preview_codex_done",
            include_bytes!("../../tests/corpus/preview_codex_done.bin"),
            &CodexSummary,
            // The indented completion row, cut before its clock time.
            "GPT-6.1-Sol high · Worked for 1s",
            "codex:worked",
        ),
        Case(
            "preview_claude_waiting",
            include_bytes!("../../tests/corpus/preview_claude_waiting.bin"),
            &ClaudeSummary,
            // The welcome header is absent, so there is no model prefix.
            "Waiting for 1 background agent to finish",
            "claude:waiting",
        ),
        Case(
            "preview_claude_workflow_wait",
            include_bytes!("../../tests/corpus/preview_claude_workflow_wait.bin"),
            &ClaudeSummary,
            // The roster below the input box is excluded from the status.
            "Waiting for 1 dynamic workflow to finish",
            "claude:waiting",
        ),
        Case(
            "preview_codex_hint_row",
            include_bytes!("../../tests/corpus/preview_codex_hint_row.bin"),
            &CodexSummary,
            // No status line means no model prefix.
            "Working",
            "codex:working",
        ),
        Case(
            "preview_codex_approval",
            include_bytes!("../../tests/corpus/preview_codex_approval.bin"),
            &CodexSummary,
            "awaiting approval",
            "codex:approval-menu",
        ),
        Case(
            "preview_grok_working",
            include_bytes!("../../tests/corpus/preview_grok_working.bin"),
            &GrokSummary,
            "Grok 4.5 (xhigh) · Sleep 5 seconds then echo ok…",
            "grok:spinner",
        ),
        Case(
            "preview_grok_worked",
            include_bytes!("../../tests/corpus/preview_grok_worked.bin"),
            &GrokSummary,
            "Grok 4.5 (xhigh) · Worked for 8.7s",
            "grok:worked",
        ),
        Case(
            "preview_grok_background_tasks",
            include_bytes!("../../tests/corpus/preview_grok_background_tasks.bin"),
            &GrokSummary,
            // The spinner row is read over the Tasks panel of the
            // backgrounded command.
            "Grok 4.7 (high) · Waiting for response…",
            "grok:spinner",
        ),
        Case(
            "preview_grok_waiting_subagent",
            include_bytes!("../../tests/corpus/preview_grok_waiting_subagent.bin"),
            &GrokSummary,
            "Grok 4.7 (high) · Waiting for subagent…",
            "grok:spinner",
        ),
        Case(
            "preview_agy_working",
            include_bytes!("../../tests/corpus/preview_agy_working.bin"),
            &AgySummary,
            // Read through the tip row; stop before the `○ Running (…)` tool row.
            "Gemini Helium (low) · Running command...",
            "agy:spinner",
        ),
        Case(
            "preview_agy_working_thought",
            include_bytes!("../../tests/corpus/preview_agy_working_thought.bin"),
            &AgySummary,
            // Text cut by agy itself, with the `...` kept and the counter removed.
            "Gemini Helium (low) · Word count pacing tracks closely against the drafted narrative blocks. Initial pacing looks solid, but expanding...",
            "agy:spinner",
        ),
        Case(
            "preview_agy_working_subagent",
            include_bytes!("../../tests/corpus/preview_agy_working_subagent.bin"),
            &AgySummary,
            // Exclude the subagent panel and its rule below the composer.
            "Gemini Helium (low) · Generating...",
            "agy:spinner",
        ),
        Case(
            "preview_agy_working_queued",
            include_bytes!("../../tests/corpus/preview_agy_working_queued.bin"),
            &AgySummary,
            // Read through two queued messages and the tip row.
            "Gemini Helium (low) · Running command...",
            "agy:spinner",
        ),
        Case(
            "preview_agy_working_draft",
            include_bytes!("../../tests/corpus/preview_agy_working_draft.bin"),
            &AgySummary,
            // Three draft rows between the composer rules.
            "Gemini Helium (low) · Running command...",
            "agy:spinner",
        ),
        Case(
            "preview_agy_idle",
            include_bytes!("../../tests/corpus/preview_agy_idle.bin"),
            &AgySummary,
            "Gemini Helium (low) · Antigravity CLI",
            "agy:idle",
        ),
        Case(
            "preview_agy_done",
            include_bytes!("../../tests/corpus/preview_agy_done.bin"),
            &AgySummary,
            // Neither the reply nor the `● Ran (…)` row is a status.
            "Gemini Helium (low) · Antigravity CLI",
            "agy:idle",
        ),
        Case(
            "preview_agy_subagent",
            include_bytes!("../../tests/corpus/preview_agy_subagent.bin"),
            &AgySummary,
            // A subagent is running, but no status row is painted.
            "Gemini Helium (low) · Antigravity CLI",
            "agy:idle",
        ),
    ];
    // Exercise both title paths against screens without structural anchors:
    // retained OSC titles on the primary screen and live announces on the
    // alternate screen.
    struct Titled(
        &'static str,
        &'static [u8],
        &'static dyn SummaryAdapter,
        &'static str,
        bool,
    );
    let titles = [
        Titled(
            "preview_omp_idle_titled",
            include_bytes!("../../tests/corpus/preview_omp_idle_titled.bin"),
            &OmpSummary,
            "fix the parser",
            false,
        ),
        Titled(
            "preview_omp_working_titled",
            include_bytes!("../../tests/corpus/preview_omp_working_titled.bin"),
            &OmpSummary,
            "List files in current directory",
            true,
        ),
        Titled(
            "preview_grok_idle_titled",
            include_bytes!("../../tests/corpus/preview_grok_idle_titled.bin"),
            &GrokSummary,
            "Run ls -la list directory file names",
            false,
        ),
        // Expect a `┃`-fenced option list instead of the input box.
        Titled(
            "preview_grok_permission",
            include_bytes!("../../tests/corpus/preview_grok_permission.bin"),
            &GrokSummary,
            AWAITING_APPROVAL,
            false,
        ),
        // Exercise the title tier with the input box present and
        // `◆ Waiting for plan approval` in the probe row.
        Titled(
            "preview_grok_plan_approval",
            include_bytes!("../../tests/corpus/preview_grok_plan_approval.bin"),
            &GrokSummary,
            AWAITING_APPROVAL,
            false,
        ),
        Titled(
            "preview_grok_question",
            include_bytes!("../../tests/corpus/preview_grok_question.bin"),
            &GrokSummary,
            AWAITING_APPROVAL,
            false,
        ),
    ];
    // Fixture names start with the program word: require a positive case for
    // every registered harness, in whichever tier carries its state.
    for a in crate::harness::AGENTS {
        let program = a.harness.shape().0;
        let prefix = format!("preview_{program}_");
        assert!(
            cases.iter().any(|Case(name, ..)| name.starts_with(&prefix))
                || titles
                    .iter()
                    .any(|Titled(name, ..)| name.starts_with(&prefix)),
            "a new adapter needs a positive corpus fixture named {prefix}*"
        );
    }
    for Case(name, bytes, adapter, text, rule) in cases {
        assert!(
            rule_state(rule).is_some(),
            "{rule}: a new rule id must be classified in rule_state"
        );
        let got = corpus(bytes, adapter, 120);
        assert_eq!(got, anchor(text, rule), "{name}");
    }
    for Titled(name, bytes, adapter, text, working) in titles {
        let got = corpus(bytes, adapter, 120);
        assert_eq!(got, titled(text, working), "{name}");
    }
}

/// Check every emitted rule ID against its classification, and both derived
/// predicates against it. Require `None` for unregistered IDs such as typos and IDs
/// from future adapters. Fail if an adapter adds a matcher without adding its
/// classification here.
#[test]
fn rule_state_classifies_every_emitted_id() {
    use RuleState::{AwaitsUser, Other, Working};
    let table = [
        ("claude:spinner", Working),
        ("codex:working", Working),
        ("grok:spinner", Working),
        ("agy:spinner", Working),
        ("claude:approval-menu", AwaitsUser),
        ("claude:waiting", Other),
        ("codex:approval-menu", AwaitsUser),
        ("codex:ran", Other),
        ("codex:worked", Other),
        ("grok:worked", Other),
        ("agy:idle", Other),
        ("osc7501:working", Working),
        ("osc7501:blocked", AwaitsUser),
        ("osc7501:done", Other),
        ("osc7501:idle", Other),
        ("osc7501:error", Other),
    ];
    for (rule, state) in table {
        assert_eq!(rule_state(rule), Some(state), "{rule}");
        assert_eq!(rule_reports_working(rule), Some(state == Working), "{rule}");
        assert_eq!(rule_awaits_user(rule), state == AwaitsUser, "{rule}");
    }
    for rule in ["osc7501:clear", "claude:spinne", "claude:", ""] {
        assert_eq!(rule_state(rule), None, "{rule:?}");
        assert_eq!(rule_reports_working(rule), None, "{rule:?}");
        assert!(!rule_awaits_user(rule), "{rule:?}");
    }
}

/// Replace the composer rules in the 0.174.0 fixtures with blank rows and require the
/// same preview. Cover both colour-query outcomes: unanswered, with rules; answered,
/// with a filled background box and blank rows in place of the rules.
#[test]
fn corpus_codex_0174_resolves_alike_without_the_composer_rules() {
    let rule = "─".repeat(120);
    for (name, bytes) in [
        (
            "preview_codex_working",
            &include_bytes!("../../tests/corpus/preview_codex_working.bin")[..],
        ),
        (
            "preview_codex_queued",
            &include_bytes!("../../tests/corpus/preview_codex_queued.bin")[..],
        ),
        (
            "preview_codex_done",
            &include_bytes!("../../tests/corpus/preview_codex_done.bin")[..],
        ),
        (
            "preview_codex_idle",
            &include_bytes!("../../tests/corpus/preview_codex_idle.bin")[..],
        ),
    ] {
        let text = std::str::from_utf8(bytes).unwrap();
        assert_eq!(text.matches(&rule).count(), 2, "{name}: one rule pair");
        let boxed = text.replace(&rule, "");
        assert_eq!(
            corpus(boxed.as_bytes(), &CodexSummary, 120),
            corpus(bytes, &CodexSummary, 120),
            "{name}"
        );
    }
}

/// Idle and post-turn screens have no anchor and resolve to the
/// alternate-screen marker. The claude idle screen is the launch state (`Try
/// "…"` placeholder, `● high · /effort` hint row, header still connecting);
/// the done screen has `✻ Sautéed for 17s · done 4:14 PM` as the first
/// column-0 row above a box holding a typed draft: no `…`, so it is rejected
/// as a foreign row. The codex idle screen is the 0.174.0 launch state:
/// the command list above the ruled placeholder composer, nothing between them.
#[test]
fn corpus_idle_states_fall_through() {
    let cases: [(&str, &[u8], &dyn SummaryAdapter); 5] = [
        (
            "preview_claude_idle",
            include_bytes!("../../tests/corpus/preview_claude_idle.bin"),
            &ClaudeSummary,
        ),
        (
            "preview_claude_done",
            include_bytes!("../../tests/corpus/preview_claude_done.bin"),
            &ClaudeSummary,
        ),
        (
            "preview_codex_idle",
            include_bytes!("../../tests/corpus/preview_codex_idle.bin"),
            &CodexSummary,
        ),
        (
            "preview_grok_idle",
            include_bytes!("../../tests/corpus/preview_grok_idle.bin"),
            &GrokSummary,
        ),
        (
            "preview_grok_splash",
            include_bytes!("../../tests/corpus/preview_grok_splash.bin"),
            &GrokSummary,
        ),
    ];
    for (name, bytes, adapter) in cases {
        let got = corpus(bytes, adapter, 120);
        assert_eq!(got, marker(), "{name}");
    }
}

/// Without a title announce, omp's 18.8.7 screens fall through to the
/// composer gutter in the floor tier: nothing anchors on the idle band, and
/// nothing anchors on the working row or band either.
#[test]
fn corpus_omp_screens_fall_through_to_the_floor() {
    for (name, bytes) in [
        (
            "preview_omp_idle",
            &include_bytes!("../../tests/corpus/preview_omp_idle.bin")[..],
        ),
        (
            "preview_omp_working",
            &include_bytes!("../../tests/corpus/preview_omp_working.bin")[..],
        ),
    ] {
        let got = corpus(bytes, &OmpSummary, 120);
        assert_eq!(got, floor("╰─"), "{name}");
    }
}

/// Resolve the 38-column agy screen at its own width: the composer rules are 38
/// characters wide, and the right side of the footer is not painted, so expect no label.
#[test]
fn corpus_agy_narrow_screen_anchors() {
    let got = corpus(
        include_bytes!("../../tests/corpus/preview_agy_working_w38.bin"),
        &AgySummary,
        38,
    );
    assert_eq!(got, anchor("Running command...", "agy:spinner"));
}

/// Match nothing on agy's approval and `/model` screens, and use the floor. In the
/// approval, a menu is painted in place of the composer; the `/model` dialog is painted
/// below a composer that is still on the screen. Read the label from both footers.
#[test]
fn corpus_agy_dialogs_fall_through_to_the_floor() {
    let approval_footer = format!(
        "esc to cancel{}Gemini Helium · low · ⚑ 1 needs you · alt+[ agents",
        " ".repeat(57)
    );
    for (name, bytes, text) in [
        (
            "preview_agy_approval",
            &include_bytes!("../../tests/corpus/preview_agy_approval.bin")[..],
            approval_footer.as_str(),
        ),
        (
            "preview_agy_model_dialog",
            &include_bytes!("../../tests/corpus/preview_agy_model_dialog.bin")[..],
            "auto · Gemini Helium · low",
        ),
    ] {
        assert_eq!(corpus(bytes, &AgySummary, 120), floor(text), "{name}");
        let mut emu = crate::testutil::corpus_emulator();
        emu.process(bytes);
        assert_eq!(
            AgySummary.model_label(&emu.live_rows()),
            Some("Gemini Helium (low)".to_string()),
            "{name}"
        );
    }
}

/// Status-shaped conversation text does not extract.
/// The claude fixtures quote an approval menu in the conversation; the
/// codex fixtures hold `• Ran` in scrollback behind a finished turn.
#[test]
fn corpus_body_shaped_text_never_extracts() {
    // Menu in the body, spinner live: prefer the pinned spinner.
    let got = corpus(
        include_bytes!("../../tests/corpus/preview_claude_body_menu.bin"),
        &ClaudeSummary,
        120,
    );
    assert_eq!(got, anchor("Fable 5.1 (high) · Hashing…", "claude:spinner"));

    // Menu touching the chrome window on an idle screen: abort, marker.
    let got = corpus(
        include_bytes!("../../tests/corpus/preview_claude_body_menu_idle.bin"),
        &ClaudeSummary,
        120,
    );
    assert_eq!(got, marker());

    // Body prose between spinner-shaped text and the task list yields the marker.
    let got = corpus(
        include_bytes!("../../tests/corpus/preview_claude_body_above_tasklist.bin"),
        &ClaudeSummary,
        120,
    );
    assert_eq!(got, marker());

    // Prior-turn `• Ran` in scrollback with the turn finished: the scan
    // stops at the reply bullet and the floor tier reports the screen.
    let got = corpus(
        include_bytes!("../../tests/corpus/preview_codex_scrollback.bin"),
        &CodexSummary,
        120,
    );
    assert_eq!(
        got,
        floor("gpt-5.6-sol high · 5.26K used · 28.2K in · 78 out")
    );

    // Check the same on 0.162.1's alternate screen, before turn details were collapsed
    // by default. With `• Ran curl …` and its `└` output behind the `• HTTP/2 200`
    // reply bullet, stop at the bullet and report the marker.
    let got = corpus(
        include_bytes!("../../tests/corpus/preview_codex_ran_done.bin"),
        &CodexSummary,
        120,
    );
    assert_eq!(got, marker());

    // A modal-shaped menu quoted in the body with the live composer
    // below it: the composer suppresses the approval match, the quote
    // is foreign to the status scan, and the floor tier reports.
    let got = corpus(
        include_bytes!("../../tests/corpus/preview_codex_body_menu.bin"),
        &CodexSummary,
        120,
    );
    assert_eq!(got, floor("gpt-5.6-sol high · 0 in · 0 out"));

    // `• Ran` visible mid-turn with `• Working` at the pin: prefer live status.
    let got = corpus(
        include_bytes!("../../tests/corpus/preview_codex_working_over_ran.bin"),
        &CodexSummary,
        120,
    );
    assert_eq!(got, anchor("gpt-5.6-sol high · Working", "codex:working"));

    // Grok `Subagent running:` as body text above the idle box: that row is
    // the probe and is refused, the same marker fall-through as idle.
    let got = corpus(
        include_bytes!("../../tests/corpus/preview_grok_subagent_scrollback.bin"),
        &GrokSummary,
        120,
    );
    assert_eq!(got, marker());
}

/// 80-column truncation: status rows are cut at a word boundary with the CLI's own
/// ellipsis. Extract by head match and preserve that ellipsis in the suffix.
#[test]
fn corpus_truncated_rows_still_anchor() {
    let got = corpus(
        include_bytes!("../../tests/corpus/preview_trunc_claude.bin"),
        &ClaudeSummary,
        80,
    );
    // With no welcome header on the narrow screen, omit the label.
    assert_eq!(got, anchor("Hashing…", "claude:spinner"));

    let got = corpus(
        include_bytes!("../../tests/corpus/preview_trunc_codex.bin"),
        &CodexSummary,
        80,
    );
    assert_eq!(
        got,
        anchor(
            "gpt-5.6-sol high · Working · 1 background terminal running",
            "codex:working"
        )
    );

    let got = corpus(
        include_bytes!("../../tests/corpus/preview_trunc_grok.bin"),
        &GrokSummary,
        80,
    );
    assert_eq!(
        got,
        anchor(
            "Grok 4.5 (xhigh) · Sleep 5 seconds then echo…",
            "grok:spinner"
        )
    );
}

/// The codex 0.147.0 reasoning layout replays at its fixture-native width.
#[test]
fn corpus_codex_0_147_rows_anchor() {
    // The status header remains verbatim. Transcript rows above it do not
    // surface, and the absent status line contributes no model prefix.
    let got = corpus(
        include_bytes!("../../tests/corpus/preview_codex_reasoning.bin"),
        &CodexSummary,
        80,
    );
    assert_eq!(got, anchor("Investigating rendering code", "codex:working"));
}

/// At 30 columns, a wrapped status ellipsis fails the structure check and
/// resolves to the alternate-screen marker.
#[test]
fn corpus_wrapped_ellipsis_falls_through() {
    let got = corpus(
        include_bytes!("../../tests/corpus/preview_wrap_grok.bin"),
        &GrokSummary,
        30,
    );
    assert_eq!(got, marker());
}

/// Non-agent TUIs on the alternate screen resolve through the
/// title/marker tiers with an adapter installed exactly as without one:
/// the anchor tier never fires on foreign screens.
#[test]
fn corpus_non_agent_tuis_keep_their_tiers() {
    for (name, bytes) in [
        (
            "vim_session",
            &include_bytes!("../../tests/corpus/vim_session.bin")[..],
        ),
        (
            "less_altscreen",
            &include_bytes!("../../tests/corpus/less_altscreen.bin")[..],
        ),
    ] {
        // Cut before the final alt-screen exit so the TUI still owns the
        // screen, as it does for the task's whole interactive life.
        let cut = bytes
            .windows(8)
            .rposition(|w| w == b"\x1b[?1049l")
            .expect("fixture exits the alt screen");
        let mut emu = crate::testutil::corpus_emulator();
        emu.process(&bytes[..cut]);
        assert!(emu.alternate_screen(), "{name}: alt screen active at cut");
        let mut st = PreviewState::new();
        let with = st
            .resolve(Instant::now(), &emu, Some(&ClaudeSummary))
            .clone();
        let mut st = PreviewState::new();
        let without = st.resolve(Instant::now(), &emu, None).clone();
        assert_eq!(with, without, "{name}: the adapter must change nothing");
        assert_eq!(with.source, PreviewSource::Marker, "{name}");
    }
}

/// Append one OSC 7501 record to `fixture`: `fields`, base64-encoded `msg`
/// when supplied, and the BEL or ST terminator `end`. Use synthetic records to
/// exclude the real session URLs in raw probe captures.
fn with_status(fixture: &[u8], fields: &str, msg: Option<&str>, end: &str) -> Vec<u8> {
    use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
    let msg = msg.map_or_else(String::new, |m| format!(":msg={}", B64.encode(m)));
    let mut bytes = fixture.to_vec();
    bytes.extend_from_slice(format!("\x1b]7501;{fields}{msg}{end}").as_bytes());
    bytes
}

/// Prefer reported state, rule, and message over corpus screen matches.
#[test]
fn corpus_program_status_outranks_the_screen() {
    // Claude draws no spinner while its main thread is idle waiting on a
    // background shell. Use the reported status to identify ongoing work.
    let bytes = with_status(
        include_bytes!("../../tests/corpus/preview_claude_idle.bin"),
        "state=working:app=claude-code",
        Some("1 shell still running"),
        "\x07",
    );
    assert_eq!(
        corpus(&bytes, &ClaudeSummary, 120),
        anchor(
            "Fable 5.1 (high) · 1 shell still running",
            "osc7501:working"
        ),
        "claude background shell"
    );

    // omp's permission prompt, ST-terminated as omp sends it.
    let bytes = with_status(
        include_bytes!("../../tests/corpus/preview_omp_idle.bin"),
        "state=blocked:kind=permission:app=omp",
        Some("Allow tool: bash Command: echo hi"),
        "\x1b\\",
    );
    assert_eq!(
        corpus(&bytes, &OmpSummary, 120),
        anchor("Allow tool: bash Command: echo hi", "osc7501:blocked"),
        "omp permission"
    );

    // For a failed Codex turn without `msg`, use the bare state and prefix
    // it with the model label from the status line.
    let bytes = with_status(
        include_bytes!("../../tests/corpus/preview_codex_idle.bin"),
        "state=error:app=codex",
        None,
        "\x1b\\",
    );
    assert_eq!(
        corpus(&bytes, &CodexSummary, 120),
        anchor("GPT-6.1-Sol high · error", "osc7501:error"),
        "codex error"
    );

    // Prefer Claude's reported idle state over its spinner row, but keep
    // the spinner text when no message was reported.
    let bytes = with_status(
        include_bytes!("../../tests/corpus/preview_claude_working.bin"),
        "state=idle:app=claude-code",
        None,
        "\x07",
    );
    assert_eq!(
        corpus(&bytes, &ClaudeSummary, 120),
        anchor("Fable 5.1 (high) · Moonwalking…", "osc7501:idle"),
        "claude idle over a spinner"
    );
}
