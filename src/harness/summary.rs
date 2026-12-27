//! Display-only summary adapters for the Anchor tier of the dashboard preview. Extract
//! status text from an agent CLI's bottom chrome.
//!
//! # Display-only contract
//!
//! Adapter output is rendered in the dashboard and never inserted into a shell command.
//! It is therefore outside the session-ID validation boundary in
//! [`is_uuid`](super::is_uuid).
//!
//! # Title tiers
//!
//! Normalize terminal titles for the preview cascade's Title tiers. On the alternate
//! screen, use the sanitized captured title when normalization is unsuccessful. On the
//! primary screen, render a retained title only when its shape is recognized by the
//! adapter: the terminal title may have been replaced by another inline program.
//! Return normalized text and a [`RuleState`] for each recognized title. Use
//! [`RuleState::Working`] during an active turn and [`RuleState::AwaitsUser`] when
//! the agent needs input. If no adapter recognizes a title on the alternate screen,
//! keep the captured title verbatim as [`RuleState::Other`].
//!
//! # Anchor discipline
//!
//! Status-shaped text can also appear in scrollback or conversation content. In each
//! matcher, distinguish live status from that content:
//!
//! 1. Locate the chrome region structurally (claude's separator-pair input
//!    box, codex's composer, grok's bordered input box, agy's ruled composer)
//!    and limit status candidates relative to it.
//! 2. Return `None` when the expected structure is absent or inconsistent.
//! 3. Preserve CLI-generated ellipsis truncation.
//!
//! During normalization, omit spinner glyphs, elapsed counters, throughput data,
//! and key hints; preserve the CLI's status text. Synthesize `awaiting approval`
//! only for approval menus (Claude's dialog and Codex's modal), omp's `!` title
//! (its only on-screen blocked signal), and grok's blocked titles (`⚠ Action required`,
//! `Running Plan: Exit`, `Waiting for answers: …`). For grok's blocked states, normalize
//! the announced title; no structural match exists for them. For agy's composer without
//! a status row, return the program's name in place of a status. See `tests/corpus`
//! for supported screen structures.

use crate::preview::SummaryAdapter;

/// Preview text shared by approval-menu matchers and an OSC 7501
/// `blocked kind=permission` record without a `msg`.
pub const AWAITING_APPROVAL: &str = "awaiting approval";

/// Agent activity inferred from an anchor rule ID or a normalized title.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleState {
    /// An agent in a turn, drawn with `●`.
    Working,
    /// An agent waiting for the user to answer a dialog or prompt.
    AwaitsUser,
    /// An agent at rest, finished, or passively waiting. For example, classify Claude
    /// waiting on background agents (`claude:waiting`) as passive.
    Other,
}

/// Classify each emitted anchor rule ID. Return `None` for unknown IDs. Include every
/// ID from the adapters and the OSC 7501 tier (`crate::preview`) to check every
/// classification in the corpus test.
pub fn rule_state(rule: &str) -> Option<RuleState> {
    match rule {
        "claude:spinner" | "codex:working" | "grok:spinner" | "agy:spinner" | "osc7501:working" => {
            Some(RuleState::Working)
        }
        "claude:approval-menu" | "codex:approval-menu" | "osc7501:blocked" => {
            Some(RuleState::AwaitsUser)
        }
        "claude:waiting" | "codex:ran" | "codex:worked" | "grok:worked" | "agy:idle"
        | "osc7501:done" | "osc7501:idle" | "osc7501:error" => Some(RuleState::Other),
        _ => None,
    }
}

/// Return whether we classify `rule` as a turn in progress per [`rule_state`].
/// Return `None` for unknown IDs.
pub fn rule_reports_working(rule: &str) -> Option<bool> {
    rule_state(rule).map(|s| s == RuleState::Working)
}

/// Return `true` only when we classify `rule` as [`RuleState::AwaitsUser`].
pub fn rule_awaits_user(rule: &str) -> bool {
    rule_state(rule) == Some(RuleState::AwaitsUser)
}

/// Whether `c` is a Unicode Braille Patterns code point used as a spinner
/// frame by the supported CLIs.
fn braille_frame(c: char) -> bool {
    ('\u{2800}'..='\u{28FF}').contains(&c)
}

/// Return the text after a leading frame character accepted by `is_frame`
/// and a single space.
fn after_frame(s: &str, is_frame: impl Fn(char) -> bool) -> Option<&str> {
    let mut chars = s.chars();
    (is_frame(chars.next()?) && chars.next()? == ' ').then_some(chars.as_str())
}

/// Return the text after a leading run of one or more ASCII digits.
fn after_digits(s: &str) -> Option<&str> {
    let rest = s.trim_start_matches(|c: char| c.is_ascii_digit());
    (rest.len() < s.len()).then_some(rest)
}

/// Check whether the trimmed row starts with `open` and ends with `close`.
fn box_edge(row: &str, open: char, close: char) -> bool {
    let t = row.trim();
    t.starts_with(open) && t.ends_with(close)
}

/// The status phrase of a spinner row: a frame char accepted by `is_frame`,
/// a space, then text through the first `…` inclusive. The phrase must open
/// alphanumeric; past that it is task-derived and unconstrained. Trailing
/// text is left for the caller to interpret.
fn spinner_text(row: &str, is_frame: impl Fn(char) -> bool) -> Option<String> {
    let rest = after_frame(row, is_frame)?;
    let text = &rest[..rest.find('…')? + '…'.len_utf8()];
    text.chars()
        .next()?
        .is_alphanumeric()
        .then(|| text.to_string())
}

/// Keep nonempty ` · `-separated segments not matched by `drop`, preserving
/// their order and separator prefixes.
fn slow_segments(tail: &str, drop: impl Fn(&str) -> bool) -> String {
    let mut out = String::new();
    for seg in tail.split(" · ") {
        let seg = seg.trim();
        if seg.is_empty() || drop(seg) {
            continue;
        }
        out.push_str(" · ");
        out.push_str(seg);
    }
    out
}

// ---------------------------------------------------------------- claude --

/// Accepted claude spinner frames. A frame matches only when followed by a
/// space and an `…`-terminated status phrase.
const CLAUDE_SPINNER: &[char] = &['·', '✢', '✳', '✶', '✻', '✽'];

/// Maximum nonblank rows inspected above the input box. Exclude blank rows from the
/// limit; count indented hint and task-list rows.
const CLAUDE_STATUS_WINDOW: usize = 16;

/// claude (alt screen). Working state: a column-0 spinner row above the input box's top
/// separator, within [`CLAUDE_STATUS_WINDOW`] nonblank rows of it. Approval state: the
/// input box is replaced entirely by the dialog; match the menu only when that box is
/// gone.
pub struct ClaudeSummary;

impl SummaryAdapter for ClaudeSummary {
    fn live_preview(&self, rows: &[String]) -> Option<(String, &'static str)> {
        match claude_box_top(rows) {
            Some(top) => claude_spinner_status(rows, top),
            // Consider approval menus only when the normal input box is absent.
            None => claude_approval(rows),
        }
    }

    fn model_label(&self, rows: &[String]) -> Option<String> {
        claude_welcome_label(rows)
    }

    /// Classify quadrant-circle frames as working. Claude 2.1.296 emits
    /// `◐ <summary>` and `◑ <summary>` during a turn, and `✳ Claude Code` followed
    /// by `✳ <summary>` at rest. Treat [`CLAUDE_SPINNER`] as idle. Return `None` for
    /// empty payloads and other shapes, including the braille frames from Claude 2.1.209.
    fn normalize_title(&self, title: &str) -> Option<(String, RuleState)> {
        let rest = after_frame(title, |c| {
            CLAUDE_SPINNER.contains(&c) || ('\u{25D0}'..='\u{25D3}').contains(&c)
        })?;
        let state = if title.starts_with(CLAUDE_SPINNER) {
            RuleState::Other
        } else {
            RuleState::Working
        };
        // An empty payload cannot produce a usable preview.
        (!rest.is_empty()).then(|| (rest.to_string(), state))
    }
}

/// Match a full-width horizontal rule: at least 40 `─` characters after trimming.
/// Search the whole screen for the two rules around Claude's input box in
/// [`claude_box_top`]. Require at least 40 characters to exclude box borders and short
/// inline rules.
fn is_rule_row(row: &str) -> bool {
    let mut n = 0usize;
    for c in row.trim().chars() {
        if c != '─' {
            return false;
        }
        n += 1;
    }
    n >= 40
}

/// Index of the input box's top separator. The bottom-most full-width rule
/// is the box's bottom edge (only statusline rows render below it); a
/// second rule within six rows is its top edge, and a `❯`-headed row between
/// them is the input line. Body text above and statusline rows below never
/// enter the scan.
fn claude_box_top(rows: &[String]) -> Option<usize> {
    let bottom = rows.iter().rposition(|r| is_rule_row(r))?;
    let top = (bottom.saturating_sub(6)..bottom)
        .rev()
        .find(|&i| is_rule_row(&rows[i]))?;
    rows[top + 1..bottom]
        .iter()
        .any(|r| r.starts_with('❯'))
        .then_some(top)
}

/// Scan upward from the input box for a spinner or waiting row. Exclude blank rows from
/// the window; count indented rows. Reject the structure at the first other column-0
/// row, including body prose or a wrapped status tail.
fn claude_spinner_status(rows: &[String], top: usize) -> Option<(String, &'static str)> {
    let mut content = 0usize;
    for i in (0..top).rev() {
        let row = &rows[i];
        if row.is_empty() {
            continue;
        }
        content += 1;
        if content > CLAUDE_STATUS_WINDOW {
            return None;
        }
        if row.starts_with(' ') {
            continue;
        }
        if let Some(verb) = spinner_text(row, |c| CLAUDE_SPINNER.contains(&c)) {
            // Append the slow semantic tail from the spinner row's parenthetical.
            let tail = claude_semantic_tail(row);
            return Some((format!("{verb}{tail}"), "claude:spinner"));
        }
        if let Some(waiting) = claude_waiting_text(row) {
            return Some((waiting, "claude:waiting"));
        }
        // Foreign column-0 row: abort (see above).
        return None;
    }
    None
}

/// Match a spinner-framed `Waiting for {digits} {subject} to finish` row and
/// return its text verbatim. The subject must contain one to three words.
fn claude_waiting_text(row: &str) -> Option<String> {
    let text = after_frame(row, |c| CLAUDE_SPINNER.contains(&c))?;
    let rest = text.strip_prefix("Waiting for ")?;
    let middle = after_digits(rest)?
        .strip_prefix(' ')?
        .strip_suffix(" to finish")?;
    (1..=3)
        .contains(&middle.split_whitespace().count())
        .then(|| text.to_string())
}

/// The spinner parenthetical's slow semantic tail: `(1m 8s · ↓ 2.1k tokens · thinking
/// with high effort)` → ` · thinking with high effort`. Drop recognized ticker
/// segments; keep everything else in order as ` · {seg}`. Return an empty tail without
/// a parenthetical; parse an unclosed one to the cut.
fn claude_semantic_tail(row: &str) -> String {
    let Some(open) = row.find("… (") else {
        return String::new();
    };
    let inner = &row[open + "… (".len()..];
    let inner = inner.strip_suffix(')').unwrap_or(inner);
    slow_segments(inner, claude_ticker_segment)
}

/// Whether one parenthetical segment is recognized ticker churn: elapsed
/// time (each whitespace token is digits, optional dot, then `s`/`m`/`h`:
/// `6s`, `1m 8s`, `2h 3m`), token/throughput counters (`↓`/`↑`-headed or
/// `tokens`-suffixed), or the `esc to interrupt` affordance.
fn claude_ticker_segment(seg: &str) -> bool {
    if seg == "esc to interrupt"
        || seg == "tokens"
        || seg.starts_with('↓')
        || seg.starts_with('↑')
        || seg.ends_with(" tokens")
    {
        return true;
    }
    !seg.is_empty()
        && seg.split_whitespace().all(|tok| {
            let Some((num, unit)) = tok.split_at_checked(tok.len() - 1) else {
                return false;
            };
            matches!(unit, "s" | "m" | "h")
                && num.starts_with(|c: char| c.is_ascii_digit())
                && num.chars().all(|c| c.is_ascii_digit() || c == '.')
        })
}

/// Match an approval selector only when the input box is absent: `❯ 1. …`
/// with a `2. …` option below, within the last nine painted rows. Returns the
/// synthesized label `awaiting approval`.
fn claude_approval(rows: &[String]) -> Option<(String, &'static str)> {
    let last = rows.iter().rposition(|r| !r.is_empty())?;
    let i = (last.saturating_sub(8)..=last).find(|&i| rows[i].trim_start().starts_with("❯ 1. "))?;
    let next = rows[i + 1..].iter().find(|r| !r.is_empty())?;
    next.trim_start()
        .starts_with("2. ")
        .then(|| (AWAITING_APPROVAL.to_string(), "claude:approval-menu"))
}

/// Complete effort values accepted before a welcome-header ellipsis.
const CLAUDE_EFFORT: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// `Fable 5.1 with high effort` from the welcome header → `Fable 5.1 (high)`.
/// claude 2.1.296 paints a three-row logo header, logo glyphs left of the text:
///
/// ```text
///  ▐▛███▛█   Claude Code v2.1.296
/// ▝▜██████▀  Fable 5.1 with high effort · Claude Max
///  ▝▝   ▝▝   /…/scratchpad/claude-work · /rc
/// ```
///
/// The model row is the row after `Claude Code v`, found within the first
/// four rows; its first ` · ` segment is the model text. The header is the
/// stable source; user-configurable statusline rows are not parsed. With the
/// header scrolled out of view, no label is available.
fn claude_welcome_label(rows: &[String]) -> Option<String> {
    let version = rows
        .iter()
        .take(4)
        .position(|r| claude_header_text(r).starts_with("Claude Code v"))?;
    let head = claude_header_text(rows.get(version + 1)?)
        .split(" · ")
        .next()?;
    claude_model_effort(head)
}

/// The text of a welcome-header row: strip the leading logo glyphs (block
/// elements U+2580 to U+259F) and whitespace.
fn claude_header_text(row: &str) -> &str {
    row.trim_start_matches(|c: char| c.is_whitespace() || ('\u{2580}'..='\u{259F}').contains(&c))
}

/// Normalize `<model> with <effort> effort` and its ellipsis form to `<model>
/// (<effort>)`. The ellipsis form requires a complete [`CLAUDE_EFFORT`] value; return
/// `None` for a partial token.
fn claude_model_effort(head: &str) -> Option<String> {
    let (model, effort) = match head.strip_suffix(" effort") {
        Some(full) => full.rsplit_once(" with ")?,
        None => {
            let (model, effort) = head.strip_suffix('…')?.rsplit_once(" with ")?;
            CLAUDE_EFFORT.contains(&effort).then_some((model, effort))?
        }
    };
    (!model.is_empty() && !effort.is_empty()).then(|| format!("{model} ({effort})"))
}

// ----------------------------------------------------------------- codex --

/// Column-0 glyphs accepted as the Codex composer prompt.
const CODEX_PROMPT: &[char] = &['›', '»', '!'];

/// Column-0 queued-message heads allowed between the status row and composer. Match by
/// prefix to accept runtime affordances appended to a head.
const CODEX_QUEUED_HEADS: &[&str] = &[
    "• Messages to be submitted after next tool call",
    "• Messages to be submitted at end of turn",
    "• Queued follow-up inputs",
];

/// Reasoning-effort words accepted in a `model-with-reasoning` item.
const CODEX_EFFORT: &[&str] = &[
    "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "default",
];

/// Maximum indented rows crossed between the composer and the status row.
/// Queued-message blocks are exempt: their height is the user's queue
/// depth, so counting them would push the status row out of reach.
const CODEX_STATUS_WINDOW: usize = 10;

/// Codex summary adapter for the inline UI on the primary screen and the
/// fullscreen transcript on the alternate screen, with the same matchers on
/// either screen. Anchor at the composer: the bottom-most column-0 prompt-glyph
/// row that is not a modal selector. Scan above it for status rows, past the
/// composer's top rule when present, stopping at the first foreign row. Check
/// for an approval modal first, with the composer absent. Also check below the
/// composer for a status line or indented hints.
pub struct CodexSummary;

impl SummaryAdapter for CodexSummary {
    fn live_preview(&self, rows: &[String]) -> Option<(String, &'static str)> {
        if let Some(hit) = codex_approval(rows) {
            return Some(hit);
        }
        let composer = codex_composer(rows)?;
        codex_status(rows, composer)
    }

    fn model_label(&self, rows: &[String]) -> Option<String> {
        codex_model_label(rows)
    }

    /// Parse Codex terminal titles as `[head ]summary | cwd`: `cwd` for the working
    /// directory's basename, `summary` for the session name, and `head` for a braille
    /// frame or the blocked blink `[ . ] `/`[ ! ] `. No placeholder summary has been used
    /// since 0.164 (#55324). Observed titles across a first turn on 0.174.0:
    ///
    /// - Startup: `codex-work`.
    /// - Working, before session naming: `⠙ codex-work`.
    /// - Working, after session naming: `⠹ Count to twenty slowly | codex-work`.
    /// - At rest: `Count to twenty slowly | codex-work`.
    /// - Blocked: `[ . ] Action Required | Count to twenty slowly | codex-work`,
    ///   alternating with `[ ! ] `.
    ///
    /// Split at the last ` | ` and return the summary. Classify a spinner frame as
    /// working. For a blocked title, use the `[ ! ] ` phase in the preview and classify
    /// the agent as waiting for the user. Return `None` for an empty summary or bare cwd,
    /// which we render verbatim on the alternate screen. Without a ` | ` delimiter,
    /// use all the text after the title prefix. For example, normalize `⠙ codex-work`
    /// to `codex-work` with state [`RuleState::Working`].
    fn normalize_title(&self, title: &str) -> Option<(String, RuleState)> {
        let frame = after_frame(title, braille_frame);
        let blink = title
            .strip_prefix("[ . ] ")
            .or_else(|| title.strip_prefix("[ ! ] "));
        let rest = frame.or(blink).unwrap_or(title);
        let summary = match rest.rsplit_once(" | ") {
            Some((summary, _)) => summary,
            None if frame.is_some() || blink.is_some() => rest,
            None => return None,
        };
        if summary.is_empty() {
            return None;
        }
        Some(if blink.is_some() {
            (format!("[ ! ] {summary}"), RuleState::AwaitsUser)
        } else if frame.is_some() {
            (summary.to_string(), RuleState::Working)
        } else {
            (summary.to_string(), RuleState::Other)
        })
    }
}

/// `› 1. Yes, proceed (y)`: the modal's selected option row (column-0 `›`,
/// one digit, `. `).
fn codex_menu_head(row: &str) -> bool {
    row.strip_prefix("› ")
        .and_then(|r| r.strip_prefix(|c: char| c.is_ascii_digit()))
        .is_some_and(|r| r.starts_with(". "))
}

/// An unselected modal option: indented, `{digit}. `-headed.
fn codex_numbered_option(row: &str) -> bool {
    after_digits(row.trim_start()).is_some_and(|r| r.starts_with(". "))
}

/// Codex's approval modal: a selector row with an indented numbered sibling adjacent to
/// it, pinned to the last nine painted rows. A live composer is still present below a
/// quoted menu. Reject the match on any non-selector [`CODEX_PROMPT`] row after the
/// selector. Test the glyph alone: do not reinterpret a live composer as quoted content
/// during modal detection.
fn codex_approval(rows: &[String]) -> Option<(String, &'static str)> {
    let last = rows.iter().rposition(|r| !r.is_empty())?;
    let i = (last.saturating_sub(8)..=last).find(|&i| codex_menu_head(&rows[i]))?;
    // The last option has no numbered sibling below it.
    let siblings = [
        rows[..i].iter().rev().find(|r| !r.is_empty()),
        rows[i + 1..].iter().find(|r| !r.is_empty()),
    ];
    if !siblings
        .into_iter()
        .flatten()
        .any(|r| r.starts_with(' ') && codex_numbered_option(r))
    {
        return None;
    }
    rows[i + 1..]
        .iter()
        .all(|r| !r.starts_with(CODEX_PROMPT) || codex_menu_head(r))
        .then(|| (AWAITING_APPROVAL.to_string(), "codex:approval-menu"))
}

/// Return the first ` · `-separated item from the bottom-most qualifying row
/// among the last six painted rows. The status line is independent of the
/// composer and may be absent or omit the model.
///
/// Two shapes qualify:
///
/// - a `{…} in · {…} out` tail, with the model in the first item;
/// - a `model-with-reasoning` head, `{model} {effort}` with an optional third
///   word, matched by [`codex_model_with_reasoning`].
///
/// Return no label when neither shape matches. The row must also be indented:
/// the composer and reply bullets begin at column 0 and can otherwise satisfy
/// the same text shapes.
fn codex_model_label(rows: &[String]) -> Option<String> {
    let last = rows.iter().rposition(|r| !r.is_empty())?;
    (last.saturating_sub(5)..=last).rev().find_map(|i| {
        if !rows[i].starts_with(' ') {
            return None;
        }
        let row = rows[i].trim();
        let footer = codex_footer_without_warning(row)?;
        let segs: Vec<&str> = footer.split(" · ").collect();
        if segs[0].is_empty() {
            return None;
        }
        // The warning reduces footer width; an ellipsis in the model item is
        // truncation, even when the remaining words satisfy the effort shape.
        if footer != row && (segs[0].contains('…') || segs[0].contains("...")) {
            return None;
        }
        let in_out = segs.len() >= 3
            && segs[segs.len() - 2].ends_with(" in")
            && segs[segs.len() - 1].ends_with(" out");
        (in_out || codex_model_with_reasoning(segs[0])).then(|| segs[0].to_string())
    })
}

/// The warning occupies a separate right-aligned area with at least two spaces
/// before it. Its middle dot belongs to the badge, not the model status line.
fn codex_footer_without_warning(row: &str) -> Option<&str> {
    if !row.contains('⚠') {
        return Some(row);
    }
    let (footer, badge) = row.rsplit_once("  ⚠ ")?;
    let (count_label, hint) = badge
        .split_once(" · ")
        .map_or((badge, None), |(count, hint)| (count, Some(hint)));
    let count_text = count_label.split(' ').next()?;
    let count = count_text.parse::<usize>().ok()?;
    if count == 0 || count.to_string() != count_text || footer.contains('⚠') {
        return None;
    }
    if count_label != count_text {
        let suffix = if count == 1 { " warning" } else { " warnings" };
        if count_label.strip_prefix(count_text)? != suffix
            || !codex_warning_shortcut(hint?.strip_suffix(" to view")?)
        {
            return None;
        }
    } else if hint.is_some_and(|hint| !codex_warning_shortcut(hint)) {
        return None;
    }
    Some(footer.trim_end())
}

/// Warning hints are one key, a two-key chord, or the unbound command fallback.
fn codex_warning_shortcut(hint: &str) -> bool {
    if hint == "/warnings" {
        return true;
    }
    let key_label = |mut key: &str| {
        for modifier in ["ctrl+", "shift+"] {
            key = key.strip_prefix(modifier).unwrap_or(key);
        }
        // `⌥` is glued to its key (`⌥w`), unlike the `+`-joined modifiers.
        key = key
            .strip_prefix("alt+")
            .or_else(|| key.strip_prefix('⌥'))
            .unwrap_or(key);
        (key.len() == 1 && !key.starts_with(char::is_whitespace))
            || matches!(
                key,
                "enter"
                    | "space"
                    | "tab"
                    | "esc"
                    | "backspace"
                    | "delete"
                    | "del"
                    | "fwd del"
                    | "home"
                    | "end"
                    | "pgup"
                    | "pgdn"
                    | "↑"
                    | "↓"
                    | "←"
                    | "→"
            )
            || key.strip_prefix('f').is_some_and(|number| {
                number
                    .parse::<u8>()
                    .is_ok_and(|n| (1..=24).contains(&n) && n.to_string() == number)
            })
    };
    key_label(hint)
        || hint
            .match_indices(' ')
            .any(|(i, _)| key_label(&hint[..i]) && key_label(&hint[i + 1..]))
}

/// Whether an item has the accepted `model-with-reasoning` shape: two or three words,
/// with a recognized effort word second. The optional third word occupies the
/// service-tier position. Require a fixed effort word to limit false matches against
/// prose.
fn codex_model_with_reasoning(item: &str) -> bool {
    let words: Vec<&str> = item.split_whitespace().collect();
    matches!(words.len(), 2 | 3) && CODEX_EFFORT.contains(&words[1])
}

/// The composer: the bottom-most column-0 [`CODEX_PROMPT`] row that is not a modal
/// selector. The row is the glyph alone or the glyph and a space. Rows below it are
/// tolerated, never required: blank rows, the composer's bottom rule, indented
/// affordance hints (`tab to queue message`), or the status line. Hints may be
/// painted below the composer without a status line. Prefer the bottom-most glyph:
/// the same glyph is present in prompt echoes above the composer in scrollback.
fn codex_composer(rows: &[String]) -> Option<usize> {
    rows.iter().rposition(|r| {
        let mut chars = r.chars();
        chars.next().is_some_and(|c| CODEX_PROMPT.contains(&c))
            && matches!(chars.next(), None | Some(' '))
            && !codex_menu_head(r)
    })
}

/// Walk up from the composer through the status region: skip the composer's top rule
/// ([`codex_composer_rule`]), blanks, indented rows (tool-output attachments like
/// `└ ok`, wrapped continuations), and [`CODEX_QUEUED_HEADS`], then inspect the first
/// other column-0 row.
/// Extract only [`codex_worked`], [`codex_status_head`], or `• Ran ` shapes; stop at
/// any other column-0 row (a reply bullet, a `⚠` notice, a turn separator): `• Ran`
/// rows from prior turns are retained in scrollback; skip past an unknown row to
/// reach one and stale work is reported as live status. The completion row is
/// indented, so it is tested before the indentation skip. `• Ran ` is tested before
/// the status head, which is matched on structure, not on a literal verb.
fn codex_status(rows: &[String], composer: usize) -> Option<(String, &'static str)> {
    let top = match composer.checked_sub(1) {
        Some(above) if codex_composer_rule(&rows[above]) => above,
        _ => composer,
    };
    // Indented rows crossed since the last column-0 row. Exclude rows below a queued
    // head from the count to avoid exhausting the window on a deep queue.
    let mut indented = 0usize;
    for row in rows[..top].iter().rev() {
        if row.is_empty() {
            continue;
        }
        if let Some(text) = codex_worked(row) {
            return (indented <= CODEX_STATUS_WINDOW).then_some((text, "codex:worked"));
        }
        if row.starts_with(' ') {
            indented += 1;
            continue;
        }
        if CODEX_QUEUED_HEADS.iter().any(|h| row.starts_with(h)) {
            indented = 0;
            continue;
        }
        if indented > CODEX_STATUS_WINDOW {
            return None;
        }
        if let Some(cmd) = row.strip_prefix("• Ran ")
            && !cmd.is_empty()
        {
            return Some((format!("Ran {cmd}"), "codex:ran"));
        }
        if let Some((header, after_paren)) = codex_status_head(row) {
            return Some((codex_working(header, after_paren), "codex:working"));
        }
        return None;
    }
    None
}

/// Match the composer's top rule: a non-empty row of only `─`, from column 0, directly
/// above the composer. Since 0.174.0 (#63741), terminal colours are queried at startup
/// with `OSC 10;?` and `OSC 11;?`. Without a response, the composer is fenced by a rule
/// above and below. Under fleetcom, no response is sent, so always expect rules. With
/// a response, expect a filled background box without rules. Accept either layout.
/// Exempt only the rule directly above the composer; stop at a rule anywhere else.
///
/// Require no minimum length: for a PTY sized to the attached client, expect
/// viewport-width rules, including 39 `─` characters at 39 columns. Identify
/// the rule by position. Do not apply [`is_rule_row`]'s 40-character minimum here:
/// below 40 columns, we would stop at the composer's rule instead of reading past it.
fn codex_composer_rule(row: &str) -> bool {
    !row.is_empty() && row.chars().all(|c| c == '─')
}

/// `  Worked for 1s • 4:19 PM` → `Worked for 1s`: match the completion row under the
/// last reply of a turn without tool calls, indented like an attachment. Require
/// the ` • ` before the clock time to distinguish status from `Worked for` in prose.
fn codex_worked(row: &str) -> Option<String> {
    let (duration, _) = row
        .trim_start()
        .strip_prefix("Worked for ")?
        .split_once(" • ")?;
    (!duration.is_empty()).then(|| format!("Worked for {duration}"))
}

/// Split a live status row into its header and the text after the opening
/// parenthesis. The optional activity prefix is `• ` or `◦ `; the header must
/// begin alphanumeric. [`codex_interrupt_paren`] supplies the fixed structure
/// and admits rows truncated at the terminal width.
fn codex_status_head(row: &str) -> Option<(&str, &str)> {
    let rest = row
        .strip_prefix("• ")
        .or_else(|| row.strip_prefix("◦ "))
        .unwrap_or(row);
    if !rest.starts_with(char::is_alphanumeric) {
        return None;
    }
    // The header may contain parentheses (`Starting MCP servers (1/3): a, b, c`);
    // choose the first ` (` followed by a counter.
    rest.match_indices(" (").find_map(|(i, _)| {
        let after = &rest[i + " (".len()..];
        codex_interrupt_paren(after).then(|| (&rest[..i], after))
    })
}

/// Whether `s` begins with an elapsed counter and interrupt affordance. An
/// elapsed counter alone is ambiguous with conversation prose and does not
/// qualify. An unclosed affordance qualifies only when the row ends in `…`,
/// the terminal-truncation marker.
fn codex_interrupt_paren(s: &str) -> bool {
    let Some(hint) = codex_elapsed(s).and_then(|rest| rest.strip_prefix(" • ")) else {
        return false;
    };
    match hint.find(')') {
        Some(end) => hint[..end].ends_with(" to interrupt"),
        None => hint.ends_with('…'),
    }
}

/// The text after codex's compact elapsed counter, or `None` when `s` does
/// not open with one: space-separated `{digits}{unit}` fields in strictly
/// descending `h`, `m`, `s` order, ending at the seconds field (`0s`,
/// `1m 00s`, `25h 02m 03s`). A field that is not digits plus a unit (`1/3`,
/// `9.9s`) fails.
fn codex_elapsed(s: &str) -> Option<&str> {
    let mut rest = s;
    let mut units = "hms";
    loop {
        let tail = after_digits(rest)?;
        let unit = tail.chars().next()?;
        let at = units.find(unit)?;
        units = &units[at + 1..];
        let after = &tail[unit.len_utf8()..];
        if unit == 's' {
            return Some(after);
        }
        rest = after.strip_prefix(' ')?;
    }
}

/// `Working`, `7s • esc to interrupt) · 1 background terminal running · /ps
/// to view · /stop to close` → `Working · 1 background terminal running`.
/// The parenthetical is the elapsed counter plus interrupt affordance,
/// dropped whole. Without a closing parenthesis, no suffix is parsed. Of the
/// ` · ` suffixes, `/`-headed segments are key hints; every other nonempty
/// segment is preserved.
fn codex_working(header: &str, after_paren: &str) -> String {
    let tail = after_paren.find(')').map_or("", |i| &after_paren[i + 1..]);
    format!(
        "{header}{}",
        slow_segments(tail, |seg| seg.starts_with('/'))
    )
}

// ------------------------------------------------------------------ grok --

/// grok (alt screen). Use the bordered input box as the structural anchor. Read
/// the status from the first painted row above the box's top border, skipping
/// the Tasks panel: a braille spinner while working or `Worked for {n}s` after
/// a turn. Limit this tier to working and completion rows. Handle the three
/// blocked states (permission prompt, plan approval, question) through title
/// normalization: expect a `┃`-fenced dialog in place of the box for
/// permission prompts and questions, and `◆` in the probe position for plan
/// approval. See [`SummaryAdapter::normalize_title`].
pub struct GrokSummary;

impl SummaryAdapter for GrokSummary {
    fn live_preview(&self, rows: &[String]) -> Option<(String, &'static str)> {
        let (top, _) = grok_input_box(rows)?;
        // One probe row: the first painted row above the box. The splash
        // panel's hints and the session header land here in non-working
        // states and match neither shape.
        let first = rows[..top].iter().rposition(|r| !r.is_empty())?;
        // While a command sent to the background with Ctrl+B runs, grok paints
        // a Tasks panel between the status row and the box:
        //
        //     ⠹ Waiting for response… 0.1s             9.5s ⇣19.2k [stop]
        //
        //     ▾ Tasks 1
        //     ⸬ Run Sleep for 40 seconds                                0s
        //
        //    ╭───…───╮
        //
        // The panel is the `▾ Tasks {n}` header and the painted rows under
        // it; the task glyph is animated (`⸬`, `⁙`, `⋅`, `:`), so the rows
        // are not matched by shape. When the first painted row is in that
        // run, the probe is the first painted row above the header: still
        // one row, never a scan.
        let end = (0..=first)
            .rev()
            .take_while(|&i| !rows[i].is_empty())
            .find(|&i| grok_tasks_header(&rows[i]))
            .unwrap_or(first + 1);
        let probe = rows[..end].iter().rev().find(|r| !r.is_empty())?;
        let t = probe.trim_start();
        // Keep the label through its first ellipsis. Wrapped tail rows have no
        // spinner prefix, so they fail the frame check and fall through.
        if let Some(text) = spinner_text(t, braille_frame) {
            return Some((text, "grok:spinner"));
        }
        grok_worked(t).then(|| (t.to_string(), "grok:worked"))
    }

    fn model_label(&self, rows: &[String]) -> Option<String> {
        let (_, bottom) = grok_input_box(rows)?;
        grok_border_label(&rows[bottom])
    }

    /// Parse the raw `SetTitle` announcements from grok 1.0.104 before theme
    /// processing. Captured forms, with `[ - {summary}]` present once the session is
    /// named:
    /// - Splash: `grok`.
    /// - Idle: `{summary} - grok`.
    /// - Working: `{frame} - {status}[ - {summary}] - grok`.
    /// - Permission prompt: `⚠ Action required - {frame} - {status}…[ - {summary}] - grok`.
    /// - Plan approval: `{frame} - Running Plan: Exit[ - {summary}] - grok`.
    /// - Question: `{frame} - Waiting for answers: {question}…[ - {summary}] - grok`.
    ///
    /// Use the single braille character as the frame. Keep grok's live status phrase,
    /// including its own `…` truncation at roughly 40 columns. Read the session name
    /// from the summary segment.
    ///
    /// Return [`AWAITING_APPROVAL`] with [`RuleState::AwaitsUser`] for the exact
    /// `⚠ Action required` prefix, `Running Plan: Exit` status, or
    /// `Waiting for answers: ` status prefix, even with a spinner frame.
    /// Treat `Waiting for response…` as an ordinary working status.
    /// For working titles, remove the frame and return
    /// the first status segment. For idle titles, return the summary. Split on ` - `
    /// between status and session name; keep only the first segment after the frame,
    /// even with ` - ` inside the status.
    ///
    /// Return `None` for a title without the ` - grok` suffix, bare `grok`, or an
    /// empty status or summary. If normalization fails on grok's alternate screen,
    /// preserve the captured title verbatim.
    fn normalize_title(&self, title: &str) -> Option<(String, RuleState)> {
        let rest = title.strip_suffix(" - grok")?;
        if rest.starts_with("⚠ Action required") {
            return Some((AWAITING_APPROVAL.to_string(), RuleState::AwaitsUser));
        }
        let Some(working) = after_frame(rest, braille_frame).and_then(|r| r.strip_prefix("- "))
        else {
            return (!rest.is_empty()).then(|| (rest.to_string(), RuleState::Other));
        };
        let status = working.find(" - ").map_or(working, |i| &working[..i]);
        if status == "Running Plan: Exit" || status.starts_with("Waiting for answers: ") {
            return Some((AWAITING_APPROVAL.to_string(), RuleState::AwaitsUser));
        }
        (!status.is_empty()).then(|| (status.to_string(), RuleState::Working))
    }
}

/// grok's input box: the bottom-most `╰…╯` border (the splash panel's box
/// sits higher), a `╭…╮` top border within six rows above it, and at least
/// one `│`-headed row between. Returns `(top, bottom)` border indexes.
fn grok_input_box(rows: &[String]) -> Option<(usize, usize)> {
    let bottom = rows.iter().rposition(|r| box_edge(r, '╰', '╯'))?;
    let top = (bottom.saturating_sub(6)..bottom)
        .rev()
        .find(|&i| box_edge(&rows[i], '╭', '╮'))?;
    rows[top + 1..bottom]
        .iter()
        .any(|r| r.trim_start().starts_with('│'))
        .then_some((top, bottom))
}

/// The completion row grok leaves above its box, kept verbatim: `Worked for
/// 8.7s`, with digits, `.`, and the `m`/`h`/space of longer durations
/// tolerated after a leading digit.
fn grok_worked(t: &str) -> bool {
    t.strip_prefix("Worked for ")
        .and_then(|r| r.strip_suffix('s'))
        .is_some_and(|n| {
            n.starts_with(|c: char| c.is_ascii_digit())
                && n.chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, '.' | ' ' | 'm' | 'h'))
        })
}

/// The Tasks panel header grok 1.0.50 paints above the box while a
/// backgrounded command runs: `▾ Tasks {n}` with an ASCII-digit count and
/// nothing after it.
fn grok_tasks_header(row: &str) -> bool {
    row.trim()
        .strip_prefix("▾ Tasks ")
        .and_then(after_digits)
        .is_some_and(str::is_empty)
}

/// `╰──── Grok 4.5 (xhigh) · always-approve ─╯` → `Grok 4.5 (xhigh)`: the text grok
/// embeds in its bottom border, first ` · ` segment (the second is the approval mode).
/// Return no label for a plain border with nothing after its last `─`.
fn grok_border_label(row: &str) -> Option<String> {
    let t = row.trim().strip_suffix('╯')?;
    let t = t.trim_end_matches(['─', ' ']);
    let text = &t[t.rfind('─')? + '─'.len_utf8()..];
    let label = text.trim().split(" · ").next()?.trim();
    (!label.is_empty()).then(|| label.to_string())
}

// ------------------------------------------------------------------- omp --

/// omp title-only adapter. Read omp state from its OSC 0 title; do not parse its screen.
/// Users can change the composer shape, symbol preset, and status-line segments, so
/// avoid row matchers tied to one theme. Parse these unthemed, app-level title forms
/// from omp 19.4.5: `π > label` when idle, `π {frame} label` while working (a braille
/// frame), and `π ! label` while blocked. The label is the session name, or the working
/// directory's basename before one is set. With title state turned off
/// (`tui.titleState=false`), expect `π: label` instead.
pub struct OmpSummary;

impl SummaryAdapter for OmpSummary {
    /// Return `None`: omp has no stable structural anchor. Users can change the theme,
    /// so avoid row matchers that depend on one theme.
    fn live_preview(&self, _rows: &[String]) -> Option<(String, &'static str)> {
        None
    }

    /// Normalize omp's `π {separator} {label}` and `π: {label}` titles. Extract a
    /// nonempty label after `>` or `π:`. Strip the braille frame and classify the
    /// agent as working. For `!`, return [`AWAITING_APPROVAL`] with
    /// [`RuleState::AwaitsUser`], with or without a label.
    /// Return `None` for unsupported shapes, empty idle or disabled labels, and frames
    /// without a label.
    fn normalize_title(&self, title: &str) -> Option<(String, RuleState)> {
        if let Some(label) = title.strip_prefix("π: ") {
            return (!label.is_empty()).then(|| (label.to_string(), RuleState::Other));
        }
        let mut chars = title.strip_prefix("π ")?.chars();
        let sep = chars.next()?;
        let label = match chars.next() {
            None => "",
            Some(' ') => chars.as_str(),
            Some(_) => return None,
        };
        match sep {
            '>' => (!label.is_empty()).then(|| (label.to_string(), RuleState::Other)),
            // For omp's `!` blocked state, drop the session name and use the shared
            // approval status for parity with the other harnesses.
            '!' => Some((AWAITING_APPROVAL.to_string(), RuleState::AwaitsUser)),
            // Return no normalized label for a frame without label text.
            f if braille_frame(f) => {
                (!label.is_empty()).then(|| (label.to_string(), RuleState::Working))
            }
            _ => None,
        }
    }
}

// ------------------------------------------------------------------- agy --

/// Effort words accepted in agy's footer: the values listed by `agy --help` 1.6.4.
const AGY_EFFORT: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];

/// agy (primary screen by default), from 1.6.4 screens. Anchor at the composer
/// ([`agy_composer`]) and read the status row above it:
///
/// ```text
/// ⣯ Running command... 3s
/// └ Tip: Press shift+tab to cycle modes (default, accept-edits, plan).
/// ▸ and three (alt+m to send immediately)
/// ────────────────────────────────────────────────────────────────────
/// >
/// ────────────────────────────────────────────────────────────────────
/// esc to cancel                             auto · Gemini Helium · low
/// ```
///
/// agy reports its state over OSC 7501, and that state is preferred to these rules: the
/// adapter is needed for the words. No status row is painted while a reply streams, so
/// `agy:idle` is no proof of rest. No window title is emitted under fleetcom, so no
/// title is normalized.
pub struct AgySummary;

impl SummaryAdapter for AgySummary {
    /// Return the status text under `agy:spinner`. For a composer without a status row,
    /// return `Antigravity CLI`, the name in agy's own header, under `agy:idle`: without
    /// it, the preview of a session with no reported title is the footer's key hints.
    /// Return `None` without a composer, as for approvals and dialogs.
    fn live_preview(&self, rows: &[String]) -> Option<(String, &'static str)> {
        let top = agy_composer(rows)?;
        Some(match agy_status(&rows[..top]) {
            Some(text) => (text, "agy:spinner"),
            None => ("Antigravity CLI".to_string(), "agy:idle"),
        })
    }

    fn model_label(&self, rows: &[String]) -> Option<String> {
        agy_footer_label(rows)
    }
}

/// A row of only `─` from column 0. Require no minimum length: the composer's rules are
/// as wide as the terminal, 38 characters at 38 columns.
fn agy_rule(row: &str) -> bool {
    !row.is_empty() && row.chars().all(|c| c == '─')
}

/// Index of the composer's top rule: the bottom-most two consecutive rules of equal
/// width around a draft ([`agy_draft`]), with only agy's chrome below them
/// ([`agy_below_composer`]). Never retry higher up when the rows below are foreign: a
/// dialog is open under the composer, or the pair is conversation content.
fn agy_composer(rows: &[String]) -> Option<usize> {
    let rules: Vec<usize> = (0..rows.len()).filter(|&i| agy_rule(&rows[i])).collect();
    let (top, bottom) = rules
        .windows(2)
        .rev()
        .map(|pair| (pair[0], pair[1]))
        .find(|&(top, bottom)| rows[top] == rows[bottom] && agy_draft(&rows[top + 1..bottom]))?;
    agy_below_composer(&rows[bottom + 1..], &rows[bottom]).then_some(top)
}

/// Whether `rows` are a draft: `>` alone or `> text` at column 0, then only the
/// indented or blank rows of a multi-line draft.
fn agy_draft(rows: &[String]) -> bool {
    rows.split_first().is_some_and(|(head, rest)| {
        (head == ">" || head.starts_with("> "))
            && rest.iter().all(|r| r.is_empty() || r.starts_with(' '))
    })
}

/// Whether `below` has only the rows agy paints under a live composer: the footer
/// row, after the subagent panel when there is one (indented rows closed by another
/// `rule`). Two other structures satisfy [`agy_draft`] and are excluded here:
///
/// - Two prompt echoes around a plain reply: `> prompt` is directly below an echo's rule.
/// - The composer above an open `/model` dialog: the dialog is several rows tall.
fn agy_below_composer(below: &[String], rule: &str) -> bool {
    let footer = match below.iter().position(|r| r == rule) {
        Some(end) if below[..end].iter().all(|r| r.starts_with(' ')) => &below[end + 1..],
        _ => below,
    };
    footer.first().is_none_or(|r| !r.starts_with('>'))
        && footer.iter().skip(1).all(String::is_empty)
}

/// The status text from the rows above the composer, without its frame and elapsed
/// counter. Pass only blank rows, the `└ ` tip and `▸ ` queued messages; match the first
/// other row or nothing, since any row past it is conversation content.
///
/// Require the ASCII `...` at the end of the text. agy also cuts long text with `...`,
/// kept as painted.
fn agy_status(above: &[String]) -> Option<String> {
    let row = above
        .iter()
        .rfind(|r| !(r.is_empty() || r.starts_with("└ ") || r.starts_with("▸ ")))?;
    let text = after_frame(row, braille_frame)?;
    let text = match text.rsplit_once("... ") {
        Some((head, counter)) if agy_elapsed(counter) => &text[..head.len() + "...".len()],
        _ => text,
    };
    text.strip_suffix("...")
        .is_some_and(|words| !words.trim().is_empty())
        .then(|| text.to_string())
}

/// Whether `s` is an elapsed counter: `4s`. Only counters under a minute were observed;
/// accept `h` and `m` fields too, spaced or not, so that the row of a longer turn is
/// still matched.
fn agy_elapsed(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_digit())
        && s.ends_with(['h', 'm', 's'])
        && s.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, ' ' | 'h' | 'm' | 's'))
}

/// `esc to cancel        auto · Gemini Helium · low · 1 subagent` → `Gemini Helium (low)`.
/// Read the right side of the last painted row, `[mode · ]model · effort[ · …]`: the
/// model is the segment before the first [`AGY_EFFORT`] word. The footer is painted under
/// dialogs too, so no composer is required.
///
/// The right side is preceded by a run of spaces, with or without a hint on the left.
/// Return no label for an indent of exactly two spaces: that is reply text or a left
/// hint. Return none for a custom status line without an effort segment, and none at
/// narrow widths, where the right side is not painted.
fn agy_footer_label(rows: &[String]) -> Option<String> {
    let (left, right) = rows.iter().rfind(|r| !r.is_empty())?.rsplit_once("  ")?;
    if left.is_empty() {
        return None;
    }
    let segs: Vec<&str> = right.split(" · ").collect();
    let effort = segs.iter().position(|seg| AGY_EFFORT.contains(seg))?;
    let model = segs[effort.checked_sub(1)?];
    (!model.is_empty()).then(|| format!("{model} ({})", segs[effort]))
}

#[cfg(test)]
#[path = "summary_tests.rs"]
mod tests;
