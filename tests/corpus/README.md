# PTY capture corpus

Use synthetic escape sequences to isolate parser rules, and captured PTY output to test state transitions from real terminal programs. Raw output is stored in this corpus for byte-for-byte replay through the emulator, with display and parser assertions checked against captured behavior.

## Capture method

The raw captures listed below start in a 40×120 PTY with `TERM=xterm-256color`. Feed their bytes to the emulator verbatim. The `preview_*.bin` fixtures are constructed repaints, described separately below. Versioned capture directories record their own geometry, checkpoints, and resize events; they also distinguish direct child output from an outer fleetcom client's output.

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

Use the `preview_*.bin` fixtures to verify summary-adapter extraction, normalization, and fallback behavior.

### Construction

Each fixture is a constructed repaint stream: optional alternate-screen entry, clear, home, then sanitized screen rows joined with CRLF. Replace identifying and user-configured text with alignment-preserving synthetic values.

Screen mode:

- Use the alternate screen for Claude and Grok.
- For Codex 0.162.1 and 0.174.0, capture the default alternate screen from startup: prefix the `idle`, `working`, `queued`, and `done` fixtures from 0.174.0, and `ran_done` from 0.162.1, with `1049h`.
- Use the inline layout for older Codex fixtures, omp, and agy.

Geometry is 40×120 unless noted. `preview_codex_reasoning.bin` is 40×80, bottom-anchored on a 40-row screen to reproduce the inline layout. `preview_agy_working_w38.bin` is 40×38.

### Codex

- Indentation in the hint-row and approval fixtures is approximate; match trimmed heads and column-0 structure in their tests.
- In the 0.162.1 and 0.174.0 fixtures, the first painted row is the `>_ OpenAI Codex (v…)` header, with a same-width synthetic working directory on the row below it.
- In those fixtures, the `GPT-6-Luna max · … in · … out` (0.162.1) and `GPT-6.1-Sol high · … in · … out` (0.174.0) status lines, token counters, clock times, and prompts are verbatim.
- We rebuilt the 0.174.0 fixtures on 2026-12-05 from tmux `capture-pane` text of a 40×120 session.
- With no response to Codex's `OSC 10`/`OSC 11` colour query, as under fleetcom, we observed full-width `─` rules above and below the composer. To cover the filled background box used after a response, blank those rule rows in the test and require the same preview. Before 0.174.0, we observed blank rows in those positions.

### Claude

- In the fixtures with a model prefix, the first painted rows are claude 2.1.296's three-row logo header (`Claude Code v2.1.296`, `Fable 5.1 with high effort · Claude Max`, working directory). The working directory on the header row and on the statusline row below the input box is a same-width synthetic path.
- In the fixtures captured on 2.1.296, the capture environment's `⚠ Transcript saving is off` statusline row is omitted and left empty.
- In the three fixtures whose body is from 2.1.215, the 2.1.296 header is transplanted over the old welcome box, with the box's remaining rows left empty so the body's row indexes are unchanged.
- In the waiting fixture, the header is omitted and agent-roster rows are included below the input box.
- In the task-list fixtures, generic phase names are used in a task-list layout and the header is omitted.
- In the workflow-wait fixture, generic wording is used, the header is omitted, and a long blank gap is included above the input box, with a roster below the box.

### omp

The omp fixtures use the 18.8.7 default layout: logo and tip, the status band (`π >` idle, `⠇ 4s >` working), and a `╰─` composer gutter with no top border. The working directory in the band and the tool-call path in the body are replaced with same-width synthetic values; the model text, version, and tip are verbatim.

omp has no structural tier, since its chrome is user-themeable. These fixtures are used to pin that nothing anchors on them and that omp's state comes from the title tier.

The titled fixtures reuse their untitled rows verbatim behind a title announce:

- idle: `ESC]0;π > fix the parser BEL`
- working: `ESC]0;π ⠇ List files in current directory BEL`

### Grok

- In the fixtures with a title announce, place the title immediately after entry into the alternate screen.
- For grok's blocked states, title normalization is the only matching path.
- Use a same-width synthetic value for the header path to prevent a byte-for-byte match with the captured header.

We rebuilt the three blocked-state fixtures on 2026-12-05 from grok 1.0.104 screens rendered at 40×120:

- Pair each screen with the title announced in that state, and use a representative braille spinner frame.
- Replace working-directory paths, in full and in grok's abbreviated header form, with same-width synthetic values in rows and titles.
- Preserve grok's chrome, prompts, clock times, and counters verbatim.

### agy

We built the agy fixtures on 2026-12-27 from screens of agy 1.6.4, captured the same day at 40×120 and 40×38:

- Include all 40 rows of each screen, with trailing spaces trimmed. No terminal colours are included.
- The account and path text in the header is replaced with same-width synthetic values.
- agy draws on the primary screen by default, so there is no alternate-screen entry.
- The composer is a `>` row between two `─` rules as wide as the terminal. The shorter `─` rule higher up (60 characters at 120 columns, 35 at 38) is above the echo of a submitted prompt.
- None of the fixtures is from the middle of a streamed reply, when no status row is painted either. For that state, use `preview_agy_subagent.bin`: reply text directly above the composer, without a status row.

### Fixture list

| Fixture | Scenario | Coverage |
| --- | --- | --- |
| `preview_claude_working.bin` | claude 2.1.296, captured 2026-10-10: spinner over the right-aligned `● high · /effort` hint row | `claude:spinner` extraction through an indented hint row |
| `preview_claude_working_tool.bin` | body from 2.1.215, header transplanted from 2.1.296: spinner over an indented tool-attachment row | `claude:spinner` read below the attachment row |
| `preview_claude_working_agent.bin` | claude 2.1.296, captured 2026-10-10: spinner over a backgrounded `⏺ Agent(…)` row and its `⎿` attachment, agent roster below the box | `claude:spinner` read below the attachment; roster excluded from the scan |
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
| `preview_codex_ran.bin` | codex 0.144.6, synthetic: transient completion row, not recorded in a raw capture. Since 0.174.0, expect collapsed turn details by default (`▸ Ran …`); turn off collapsing for the `• Ran` layout | `codex:ran` extraction through the `└` attachment row |
| `preview_codex_ran_done.bin` | codex 0.162.1, captured 2026-10-10, before turn details were collapsed by default; also available in 0.174.0 with collapsing turned off: finished turn, `• Ran curl -sI https://example.com` and its `└` output behind the `• HTTP/2 200` reply bullet, blank rows in place of 0.174.0's composer rules | scan stopped at the reply bullet; marker fallback on the alternate screen |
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
| `preview_grok_idle_titled.bin` | `preview_grok_idle.bin` plus a `Run ls -la list directory file names - grok` title announce | `- grok` stripped; session name rendered through the title tier |
| `preview_grok_permission.bin` | grok 1.0.104, captured 2026-12-05: Write permission prompt, `┃`-fenced option list in place of the input box; `⚠ Action required - ⠸ - Running Write … - … - grok` title announce | `⚠ Action required` prefix matched, returning `awaiting approval`; no input-box anchor |
| `preview_grok_plan_approval.bin` | grok 1.0.104, captured 2026-12-05: `plan.md` panel, `◆ Waiting for plan approval` above the input box, `plan approval` border label, `⠦ - Running Plan: Exit - … - grok` title announce | no structural match for the `◆` probe row; `awaiting approval` returned from the title tier |
| `preview_grok_question.bin` | grok 1.0.104, captured 2026-12-05: question tool, `┃`-fenced answer list in place of the input box; `⠼ - Waiting for answers: Do you prefer red or blue?… - … - grok` title announce | `Waiting for answers: ` prefix matched, returning `awaiting approval`; no input-box anchor |
| `preview_omp_idle.bin` | omp 18.8.7 idle: logo, tip, `π >` status band, `╰─` composer gutter | negative: no anchor on the band layout; fall-through to the floor tier, no marker for an inline UI |
| `preview_omp_idle_titled.bin` | `preview_omp_idle.bin` after a `π > fix the parser` title announce | idle prefix stripped and `fix the parser` rendered in the primary-screen title tier |
| `preview_omp_working.bin` | omp 18.8.7 mid tool call: `⎋ List files in current directory` working row, `⠇ 4s >` status band, composer gutter | negative: no anchor on the working row or band; fall-through to the floor tier |
| `preview_omp_working_titled.bin` | `preview_omp_working.bin` after a `π ⠇ List files in current directory` title announce | frame folded to `⠋ List files in current directory` in the primary-screen title tier |
| `preview_agy_working.bin` | agy 1.6.4, captured 2026-12-27: `⣷ Running command...` over a `└ Tip: …` row, `○ Running (sleep 3)` tool row above it | `agy:spinner` read through the tip row; label from the right side of the footer |
| `preview_agy_working_thought.bin` | agy 1.6.4, captured 2026-12-27: `⣷ Word count pacing … but expanding... 3s`, a long status cut by agy | agy's own `...` kept, elapsed counter removed |
| `preview_agy_working_subagent.bin` | agy 1.6.4, captured 2026-12-27: `⢿ Generating...` with a subagent panel and a third full-width rule below the composer | composer found above the panel; `· 1 subagent · /agents` footer segments left out of the label |
| `preview_agy_working_queued.bin` | agy 1.6.4, captured 2026-12-27: `⣯ Running command... 3s` over a tip row and two `▸ …` queued messages | `agy:spinner` read through the queued messages |
| `preview_agy_working_draft.bin` | agy 1.6.4, captured 2026-12-27: `⢿ Running command... 1s` with a three-line draft in the composer | composer matched around a multi-line draft |
| `preview_agy_working_w38.bin` | agy 1.6.4, captured 2026-12-27: `⣯ Running command... 1s` at 40×38, 38-character composer rules, no right side in the footer | no minimum rule width; no model prefix without a right side |
| `preview_agy_idle.bin` | agy 1.6.4, captured 2026-12-27: launch state with the header, a bare `>` composer, and a `Gemini Helium · low` footer without a mode | `Antigravity CLI` returned by `agy:idle` |
| `preview_agy_done.bin` | agy 1.6.4, captured 2026-12-27: finished turn, `● Ran (sleep 3)` and the reply `ok` above the composer | `agy:idle`; tool and reply rows excluded |
| `preview_agy_subagent.bin` | agy 1.6.4, captured 2026-12-27: a subagent is running and no status row is painted, reply text above the composer, subagent panel below it | `agy:idle` without a status row; the panel is not read as a status |
| `preview_agy_approval.bin` | agy 1.6.4, captured 2026-12-27: command approval, `> 1. Yes, run command` menu in place of the composer, `⚑ 1 needs you` in the footer | negative: no anchor on the menu or on a single full-width rule; floor-tier fallback, label still read |
| `preview_agy_model_dialog.bin` | agy 1.6.4, captured 2026-12-27: `/model` dialog painted below a composer that is still on the screen | negative: composer refused with foreign rows below it; floor-tier fallback, label still read |
| `preview_trunc_claude.bin` | synthetic 40×80: spinner row truncated inside its parenthetical | `Hashing…` still extracted by head match |
| `preview_trunc_codex.bin` | synthetic 40×80: working row truncated inside the `/ps` hint | head still matched; key-hint suffix omitted |
| `preview_trunc_grok.bin` | synthetic 40×80: spinner label truncated with the CLI's ellipsis | CLI's own `…` kept verbatim |
| `preview_wrap_grok.bin` | synthetic 40×30: ellipsis wrapped onto the next row | structure rejected; marker fallback |

## Codex 0.158.0 captures

The versioned directories hold raw PTY streams recorded on 2026-09-28 with the official macOS arm64 0.158.0 release executable, isolated homes, `--no-daemon`, and scripted replies from a loopback Responses server. We deleted the accompanying 0.157.1 streams on 2026-10-10: we had no matcher coverage unique to those streams. Even with 0.158.0, we are behind the current release, 0.174.0.

- [`codex_0158_preview`](codex_0158_preview/README.md) covers working status, queued input, Shift-Left draft retrieval, completed-turn rejection by the working matcher, ordinary command approval, and the terminal-input approval menu. The existing approval matcher recognizes both menus.
- [`codex_0158_terminal`](codex_0158_terminal/README.md) covers direct Codex output across resize, `/new`, alternate-screen teardown, and OSC 52 copy. Separate outer fleetcom captures show resumed history and the exact clipboard payload forwarded to the terminal.

Each directory documents provenance and replay boundaries. The terminal manifest records the capture fleetcom tree: `d138a752` plus the recorded dirty patch, not a clean release checkout. Tests replay the bytes without Codex, network access, or accounts. Replaying a saved-thread capture checks its display and clipboard output; it does not execute save/load. See [agent session resume](../../docs/agent-resume.md#codex) for the live validation.

These recordings do not establish Linux release behavior, real-account behavior, native clipboard or mouse behavior, or shared-daemon compatibility. Replay tests are portable; the live capture platform was macOS arm64.

## Validation coverage

Verify display and parser behavior against these fixtures:

- `tmux_split`, `vim_session`, `less_altscreen`, `top_live`, `shell_colors`, and `build_log` for displayed state: every plain-text row, the cursor, and selected styled cells.
- `codex_resume`, `wide_emoji`, `dec_scrollregion`, and `topregion_scroll` for parser semantics: scrollback retention, intensity stacking, charset translation, and VS16 width.
- Every raw capture in the Fixtures table for comparison of the emulator's final styled cells, text, cursor, and alternate-screen state with the terminal backend, and for a serialize-and-replay round trip.

See `src/terminal/golden.rs` for absolute display and parser expectations and terminal-backend comparisons, `src/terminal/ansi.rs` for the round trip, and `src/harness/summary_tests.rs` for preview-fixture expectations.
