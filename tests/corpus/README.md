# PTY capture corpus

Use synthetic escape sequences to isolate parser rules, and captured PTY output
to test state transitions from real terminal programs. Raw output is stored in
this corpus for byte-for-byte replay through the emulator, with display and
parser assertions checked against captured behavior.

## Capture method

The raw captures listed below start in a 40×120 PTY with
`TERM=xterm-256color`. Feed their bytes to the emulator verbatim. The
`preview_*.bin` fixtures are constructed repaints, described separately below.
Versioned capture directories record their own geometry, checkpoints, and
resize events; they also distinguish direct child output from an outer
fleetcom client's output.

## Fixtures

| Fixture | Scenario | Coverage |
| --- | --- | --- |
| `claude_resume.bin` | `claude --session-id`: one prompt, reply, `/exit` | alternate-screen teardown and final primary-screen display |
| `codex_resume.bin` | `codex resume` | top-anchored DECSTBM scroll regions (`CSI 1;N r`), reverse index, inline-TUI history insertion, and SGR-styled exit output |
| `grok_resume.bin` | `grok --session-id`: one prompt, reply, `/exit` | final primary-screen display |
| `tmux_split.bin` | `tmux` session with two splits and one command per pane | scroll regions, pane borders, full redraws |
| `vim_session.bin` | `vim -u NONE`: insert, navigate, `:set number`, `:q!` | alternate screen, cursor addressing, line editing |
| `less_altscreen.bin` | `less` over `/usr/share/dict/words`: page, `G`, `g`, `q` | alternate-screen entry and exit, full-screen paging |
| `top_live.bin` | live `top` session for approximately four seconds, then `q` | rapid full-screen redraws, HPA/VPA addressing |
| `shell_colors.bin` | `ls --color`, `git log --color`, and 16-color, 256-color, and truecolor SGR | SGR runs, color-depth coverage |
| `build_log.bin` | `cargo check` and `cargo clippy` with `CARGO_TERM_COLOR=always` | bulk scrolling output, styled diagnostics |
| `wide_emoji.bin` | `printf` output containing VS16 emoji, CJK, and combining marks | wide and zero-width characters; VS16 remains a zero-width attachment on a single-cell base |
| `dec_scrollregion.bin` | `printf` output with DEC line drawing (`ESC ( 0`) and `CSI 5;20r` | DEC charset translation; the non-top-anchored region does not scroll, and the later full-screen scroll retains one row |
| `topregion_scroll.bin` | `printf` output with `CSI 1;20r`, 34 newlines through the bottom margin, and an isolation line below the region | top-anchored-region retention pinned at 35: 34 region scrolls plus the row preserved by `ESC[2J` |

## Preview fixtures

Use the `preview_*.bin` fixtures to verify summary-adapter extraction,
normalization, and fallback behavior. Each fixture is a constructed repaint
stream: optional alternate-screen entry, clear, home, then sanitized screen rows
joined with CRLF. Claude and Grok use the alternate screen. Codex 0.162.1 and
0.174.0 run on the alternate screen from startup by default, so the codex
fixtures captured on them (`idle`, `working`, `queued`, and `done` on 0.174.0;
`ran_done` on 0.162.1) are prefixed with `1049h`; the older codex fixtures and
omp are inline. Identifying and user-configured text is replaced with
alignment-preserving synthetic values. Geometry is 40×120 unless
noted.

Geometry is 40×80 for `preview_codex_reasoning.bin`, bottom-anchored on a
40-row screen to reproduce the inline layout.

Indentation in the Codex hint-row and approval fixtures is approximate; match
trimmed heads and column-0 structure in their tests. In the codex 0.162.1 and
0.174.0 fixtures, the first painted row is the `>_ OpenAI Codex (v…)` header,
with a same-width synthetic working directory on the row below it; the
`GPT-6-Luna max · … in · … out` (0.162.1) and `GPT-6.1-Sol high · … in · … out`
(0.174.0) status lines, token counters, clock times, and prompts are verbatim.
The 0.174.0 fixtures were rebuilt on 2026-12-05 from tmux `capture-pane` text of
a 40×120 session in which codex's `OSC 10`/`OSC 11` colour query went
unanswered, as it always does under fleetcom, so full-width `─` rules fence the
composer above and below. A test blanks those rows to cover the filled-box
layout codex draws when the query is answered; before 0.174.0, the rows were
blank. In the Claude fixtures with a model prefix, the first painted rows are claude 2.1.296's three-row logo header (`Claude Code
v2.1.296`, `Fable 5.1 with high effort · Claude Max`, working directory); the
working directory on the header row and on the statusline row below the input
box is a same-width synthetic path. In the fixtures captured on 2.1.296, the
capture environment's `⚠ Transcript saving is off` statusline row is omitted
and left empty; in the three fixtures whose body is from 2.1.215, the 2.1.296
header is transplanted over the old welcome box, with the box's remaining rows
left empty so the body's row indexes are unchanged. In the Claude waiting fixture, the header is
omitted and agent-roster rows are included below the input box. In the Claude
task-list fixtures, generic phase names are used in a task-list layout and the
header is omitted. In the Claude workflow-wait fixture, generic wording is used,
the header is omitted, and a long blank gap is included above the input box
with a roster below it. The omp fixtures are
the 18.8.7 default layout: logo and tip, the status band (`π >` idle, `⠇ 4s >`
working), and a `╰─` composer gutter with no top border. The working directory
in the band and the tool-call path in the body are replaced with same-width
synthetic values; the model text, version, and tip are verbatim. omp has no
structural tier, since its chrome is user-themeable, so these fixtures pin that
nothing anchors on them and that the title tier carries omp's state. The titled
fixtures reuse their untitled rows verbatim behind a title announce: `ESC]0;π >
fix the parser BEL` for idle and `ESC]0;π ⠇ List files in current directory
BEL` for working. In the grok fixtures with a title announce, place the title
immediately after entry into the alternate screen. For grok's blocked states,
title normalization is the only matching path. Use a same-width synthetic value
for the header path to prevent a byte-for-byte match with the captured header.
The three blocked-state fixtures were rebuilt on 2026-12-05 from grok 1.0.104
screens rendered at 40×120, each paired with the title grok announced in that
state; the spinner frame in each title is a representative braille frame. Their working-directory paths, in full and in grok's abbreviated header
form, are replaced with same-width synthetic values in rows and titles; grok's
chrome, prompts, clock times, and counters are verbatim.

| Fixture | Scenario | Coverage |
| --- | --- | --- |
| `preview_claude_working.bin` | claude 2.1.296, captured 2026-10-10: spinner over the right-aligned `● high · /effort` hint row | `claude:spinner` extraction through an indented hint row |
| `preview_claude_working_tool.bin` | body from 2.1.215, header transplanted from 2.1.296: spinner over an indented tool-attachment row | `claude:spinner` read below the attachment row |
| `preview_claude_working_agent.bin` | claude 2.1.296, captured 2026-10-10: spinner over a backgrounded `⏺ Agent(…)` row and its `⎿` attachment, agent roster below the box | `claude:spinner` read below the attachment; the roster is outside the scan |
| `preview_claude_approval.bin` | claude 2.1.296, captured 2026-10-10: Bash command approval dialog, input box replaced, four-option menu | `awaiting approval` synthesized by `claude:approval-menu` |
| `preview_claude_idle.bin` | claude 2.1.296, captured 2026-10-10: launch state with the `Try "…"` placeholder, `/rc connecting…` on the header, no statusline rows yet | fall-through to the marker; the placeholder excluded from anchors |
| `preview_claude_done.bin` | claude 2.1.296, captured 2026-10-10: finished turn (`✻ Sautéed for 17s · done 4:14 PM` in the body) with a typed draft in the box | fall-through; the ellipsis-less completion row is rejected as a foreign column-0 row |
| `preview_claude_body_menu.bin` | body from 2.1.215, header transplanted from 2.1.296: approval-menu text quoted in the body while the spinner runs | the pinned spinner preferred; body menu text is ignored |
| `preview_claude_body_menu_idle.bin` | body from 2.1.215, header transplanted from 2.1.296: approval-menu text touching the chrome window, input box intact | extraction aborted at a foreign column-0 row; marker fallback |
| `preview_claude_tasklist.bin` | 2.1.215, not re-observed on 2.1.296: spinner above a six-row task-list block, agent roster below the box | `claude:spinner` through a bounded indented block |
| `preview_claude_body_above_tasklist.bin` | 2.1.215, not re-observed on 2.1.296: spinner-shaped body row above `⏺` prose and the task list | negative: status structure rejected on column-0 prose |
| `preview_codex_working.bin` | codex 0.174.0, captured 2026-12-05: `• Working (6s • esc to interrupt) · 1 background terminal running · /ps to view · /stop to close` over the indented collapsed `▸ Running sleep 15` row, composer fenced by rules | `codex:working` normalization through the composer's top rule: affordances stripped, slow suffix kept |
| `preview_codex_working_over_ran.bin` | codex 0.144.6: working with a `• Ran` row higher in the same turn | `codex:working` preferred at the pin; stale row excluded |
| `preview_codex_scrollback.bin` | codex 0.144.6: finished turn, `• Ran` from the prior turn in scrollback | scan stopped at the reply bullet; floor-tier fallback |
| `preview_codex_ran.bin` | codex 0.144.6, synthetic: transient completion row (no raw capture holds it). Since 0.174.0, codex collapses turn details by default (`▸ Ran …`); the `• Ran` layout remains with collapsing turned off | `codex:ran` extraction through the `└` attachment row |
| `preview_codex_ran_done.bin` | codex 0.162.1, captured 2026-10-10, before turn details collapsed by default; 0.174.0 still paints this layout with collapsing turned off: finished turn, `• Ran curl -sI https://example.com` and its `└` output behind the `• HTTP/2 200` reply bullet, blank rows where 0.174.0 draws composer rules | scan stopped at the reply bullet; marker fallback on the alternate screen |
| `preview_codex_queued.bin` | codex 0.174.0, captured 2026-12-05: `• Working` row separated from the composer by a `• Queued follow-up inputs` block with one `↳` message and its `⇧←` hint, composer fenced by rules | `codex:working` extracted across queued-message heads and the composer's top rule; model label from the `in · out` status line |
| `preview_codex_done.bin` | codex 0.174.0, captured 2026-12-05: finished turn, `• ok` reply over the indented `Worked for 1s • 6:40 PM` completion row, composer fenced by rules | `codex:worked` cut before the clock time |
| `preview_codex_idle.bin` | codex 0.174.0, constructed 2026-12-05 from the first-turn screen (`◦ Working (0s …)`) by blanking its submitted prompt and working rows; the command list, rules, `› Ask Codex to do anything` placeholder, and `0 in · 0 out` status line as captured | fall-through to the marker |
| `preview_codex_hint_row.bin` | codex 0.144.6, paste-derived from a 2026-07-20 sighting: working with `tab to queue message` below the composer, no status line | `codex:working` through the composer pin; no model prefix without one |
| `preview_codex_approval.bin` | codex 0.144.6, paste-derived from a 2026-07-20 sighting: approval modal, composer and status line replaced by a numbered menu | `awaiting approval` synthesized by `codex:approval-menu` |
| `preview_codex_reasoning.bin` | codex 0.147.0: status row with a reasoning phrase over an `• Explored` group and reply bullet; composer carrying text; no status line | header kept verbatim by `codex:working`; preceding `•`-headed rows excluded; no model prefix without a status line |
| `preview_codex_body_menu.bin` | codex 0.144.6, synthetic: modal-shaped menu quoted in the body, live composer below | negative: modal match suppressed with composer present; floor-tier fallback |
| `preview_claude_waiting.bin` | 2.1.215, not re-observed on 2.1.296, where the `✻ Waiting for 1 background agent to finish` row was seen only in the body after the turn: waiting on a backgrounded subagent, `⏺` prose and agent roster around the box | ellipsis-less row extracted verbatim by `claude:waiting`; no model label mid-session |
| `preview_claude_workflow_wait.bin` | 2.1.215, not re-observed on 2.1.296: waiting on a dynamic workflow, with 19 blank rows before the input box and a workflow roster below it | blank rows skipped during `claude:waiting` matching; the roster is excluded |
| `preview_grok_working.bin` | grok braille spinner with elapsed/throughput ticker | `grok:spinner` cut at the label's `…`; border label read |
| `preview_grok_worked.bin` | grok `Worked for 8.7s` completion row above the box | `grok:worked` kept verbatim |
| `preview_grok_background_tasks.bin` | grok 1.0.50, captured 2026-10-10: `⠹ Waiting for response…` spinner over the `▾ Tasks 1` panel of a command sent to the background with Ctrl+B; `⠋ - Waiting for response… - … - grok` title announce | `grok:spinner` read over the Tasks panel; border label read |
| `preview_grok_waiting_subagent.bin` | grok 1.0.50, captured 2026-10-10: `⠴ Waiting for subagent…` spinner while a subagent runs; `⠙ - Waiting for subagent… - grok` title announce | `grok:spinner`; a subagent turn is an ordinary spinner row |
| `preview_grok_subagent_scrollback.bin` | grok idle with `Subagent running:` as body text above the box | fall-through; body-shaped text is not status |
| `preview_grok_idle.bin` | grok idle session | fall-through to the marker |
| `preview_grok_splash.bin` | grok launch splash with resume hint above the box | fall-through; distinct views excluded from anchors |
| `preview_grok_idle_titled.bin` | `preview_grok_idle.bin` plus a `Run ls -la list directory file names - grok` title announce | Strip `- grok` and render the session name through the title tier |
| `preview_grok_permission.bin` | grok 1.0.104, captured 2026-12-05: Write permission prompt, `┃`-fenced option list in place of the input box; `⚠ Action required - ⠸ - Running Write … - … - grok` title announce | Match the `⚠ Action required` prefix and return `awaiting approval`; this fixture has no input-box anchor |
| `preview_grok_plan_approval.bin` | grok 1.0.104, captured 2026-12-05: `plan.md` panel, `◆ Waiting for plan approval` above the input box, `plan approval` border label, `⠦ - Running Plan: Exit - … - grok` title announce | The `◆` probe row has no structural match; return `awaiting approval` from the title tier |
| `preview_grok_question.bin` | grok 1.0.104, captured 2026-12-05: question tool, `┃`-fenced answer list in place of the input box; `⠼ - Waiting for answers: Do you prefer red or blue?… - … - grok` title announce | Match the `Waiting for answers: ` prefix and return `awaiting approval`; this fixture has no input-box anchor |
| `preview_omp_idle.bin` | omp 18.8.7 idle: logo, tip, `π >` status band, `╰─` composer gutter | negative: no anchor on the band layout; fall-through to the floor tier, no marker for an inline UI |
| `preview_omp_idle_titled.bin` | `preview_omp_idle.bin` after a `π > fix the parser` title announce | idle prefix stripped and `fix the parser` rendered in the primary-screen title tier |
| `preview_omp_working.bin` | omp 18.8.7 mid tool call: `⎋ List files in current directory` working row, `⠇ 4s >` status band, composer gutter | negative: no anchor on the working row or band; fall-through to the floor tier |
| `preview_omp_working_titled.bin` | `preview_omp_working.bin` after a `π ⠇ List files in current directory` title announce | frame folded to `⠋ List files in current directory` in the primary-screen title tier |
| `preview_trunc_claude.bin` | synthetic 40×80: spinner row truncated inside its parenthetical | `Hashing…` still extracted by head match |
| `preview_trunc_codex.bin` | synthetic 40×80: working row truncated inside the `/ps` hint | head still matched; key-hint suffix omitted |
| `preview_trunc_grok.bin` | synthetic 40×80: spinner label truncated with the CLI's ellipsis | CLI's own `…` kept verbatim |
| `preview_wrap_grok.bin` | synthetic 40×30: ellipsis wrapped onto the next row | structure rejected; marker fallback |

## Codex 0.158.0 captures

The versioned directories contain raw PTY streams from the official macOS arm64
0.158.0 release executable, recorded on 2026-09-28. Codex ran with isolated
homes, `--no-daemon`, and a loopback Responses server supplying scripted
replies. The 0.157.1 streams recorded alongside them were deleted on
2026-10-10: nothing in the matchers was pinned by them alone, and 0.158.0 itself is
behind the current release, 0.174.0.

- [`codex_0158_preview`](codex_0158_preview/README.md) covers working status,
  queued input, Shift-Left draft retrieval, completed-turn rejection by the
  working matcher, ordinary command approval, and the terminal-input approval
  menu. The existing approval matcher recognizes both menus.
- [`codex_0158_terminal`](codex_0158_terminal/README.md) covers direct Codex
  output across resize, `/new`, alternate-screen teardown, and OSC 52 copy.
  Separate outer fleetcom captures show resumed history and the exact clipboard
  payload forwarded to the terminal.

Each directory documents provenance and replay boundaries. The terminal
manifest records the capture fleetcom tree: `d138a752` plus the recorded dirty
patch, not a clean release checkout. Tests replay the bytes without Codex,
network access, or accounts. Replaying a saved-thread capture checks its display
and clipboard output; it does not execute save/load. See
[agent session resume](../../docs/agent-resume.md#codex) for the live validation.

These recordings do not establish Linux release behavior, real-account
behavior, native clipboard or mouse behavior, or shared-daemon compatibility.
Replay tests are portable; the live capture platform was macOS arm64.

## Validation coverage

Verify display and parser behavior against these fixtures:

- `tmux_split`, `vim_session`, `less_altscreen`, `top_live`, `shell_colors`,
  and `build_log` for displayed state: every plain-text row, the cursor, and
  selected styled cells.
- `codex_resume`, `wide_emoji`, `dec_scrollregion`, and `topregion_scroll` for
  parser semantics: scrollback retention, intensity stacking, charset
  translation, and VS16 width.
- Every raw capture in the Fixtures table for comparison of the emulator's final styled
  cells, text, cursor, and alternate-screen state with the terminal backend,
  and for a serialize-and-replay round trip.

See `src/terminal/golden.rs` for absolute display and parser expectations and
terminal-backend comparisons, `src/terminal/ansi.rs` for the round trip, and
`src/harness/summary_tests.rs` for preview-fixture expectations.
