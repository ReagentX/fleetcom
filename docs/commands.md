# Commands

Choose the operating mode with launch arguments. Use keys to control the dashboard, pickers, and attached PTY. `q`, `Q`, and `Ctrl-C` mean different things on each surface.

## Invocation

| Invocation | Effect |
| -- | -- |
| `fleetcom` | Connect to the daemon (autostarting it if needed) and open the dashboard |
| `fleetcom <session>` | Load a saved [session](sessions.md) at startup, then open the dashboard |
| `fleetcom --foreground` | Run the core in-process, no daemon; tasks are terminated when you quit |
| `fleetcom --scrollback <lines>` | Set per-task scrollback depth (default 2,000, max 100,000); see [Scrollback](#scrollback) |
| `fleetcom --kill` | Stop the daemon and kill every task it owns; available even while another client is attached (shutdown is requested by signal, without waiting for the socket) |
| `fleetcom --help` / `-h` | Print usage and exit |
| `fleetcom --version` / `-V` | Print the version and exit |

`--daemon` and `--codex-notify-v1` are internal. The daemon is started automatically when needed; the notify mode is run by the notifier injected into managed `codex` tasks, see [agent session resume](agent-resume.md#codex). The first non-`-` argument is treated as the session name; a second is rejected.

## Dashboard

| Key | Command |
| -- | -- |
| `↑` `↓` / `k` `j` | Move the selection |
| `Tab` / `Shift-Tab` | Jump the selection to the next / previous section |
| `Enter` | Attach to the selected task |
| `Space` | Peek at the selected task |
| `n` | New command or agent in the invocation directory (through the [spawn prompt](#the-n-spawn-prompt)) |
| `@` | New command or agent in a directory you pick |
| `/` | Jump the selection to a task by name, command, or group (through the [find palette](#the--find-palette)) |
| `s` | Cycle grouping: by state / by directory / by custom group |
| `m` | Tag the selected task "in use" (toggles) |
| `M` | Select the next tagged task in dashboard order, wrapping at the end |
| `'` | Number the first ten tagged tasks, then press a digit to attach |
| `]` | Mark the selected task as the [flagship](#the-flagship) (toggles; one at a time) |
| `Ctrl-]` | Attach to the flagship |
| `g` | Assign the selected task to a group (through the group picker) |
| `R` | Rename the selected task: a display name shown in place of the command |
| `r` | Rerun a finished task or start a stopped one; resume the conversation for a managed agent |
| `U` | [Upgrade](#upgrading-agents) an upgradable (`↑`) agent at rest: relaunch it on the new binary in the same conversation |
| `X` | Kill a running task (`TERM`, then `KILL` after 2 s), or remove a finished or stopped one |
| `w` | Save the current tasks as a session |
| `o` | Load a saved session or a recovery snapshot (through the [session picker](#the-o-session-picker)) |
| `?` | Open the [guide](#the--guide): key reference and glyph legend |
| `q` (or `Ctrl-C`) | Disconnect from the daemon; under `--foreground`, quit and stop the tasks |
| `Q` | Quit; kill the tasks and stop the daemon |

![`fleetcom` guide](img/guide.png)

### Status glyphs

| Glyph | Meaning |
| -- | -- |
| `●` | Working: the agent reports an active turn through its CLI |
| `✻` | Running: producing output, no agent signal |
| `∙` | Idle: running, but quiet |
| `✓` | Completed, exit 0 |
| `✗` | Failed: completed, non-zero exit |
| ` ` | Stopped: restored from a [session](sessions.md) and not yet started |
| `◆` | Tagged "in use" |
| `⚑` | The [flagship](#the-flagship) |
| `↑` | Upgradable: the managed agent's binary on the launch `PATH` has changed on disk since this run started, so a [rerun](#rerunning-tasks) would start the new file. Shown only on running managed tasks; press `U` to [upgrade](#upgrading-agents) |

Look for marks in the row's two leading columns, aligned left with `◆` before `⚑`. Look for `↑` immediately before the age, as in `↑ 4m`.

When you run an agent, look for `●` during an active turn and read the preview to see what a blocked agent needs, such as `awaiting approval`. Use either hand-typed commands or Agent-page launches for both indicators. Launch from the Agent page to add session resume on rerun.

After 10 seconds without output, Fleetcom moves the task under Idle. It shows `∙` unless the agent's CLI reports an active turn, in which case it shows `●`.

### Input and task lifecycle

#### Peek vs. attach

Press `Space` to peek at the selected task's live screen in a read-only overlay. Use `↑`/`↓` to move between tasks; press `Space`, `Esc`, or `q` to close. Press `Enter` from the dashboard or peek to attach and send input to the task's PTY. Terminal state and cursor position are preserved for full-screen programs such as `vim` and `htop`.

#### Attach and background

While attached, send terminal input to the child. Press `Ctrl-\` to return to the dashboard; other supported keys, including `Ctrl-C`, `Ctrl-Z`, and `Ctrl-D`, are forwarded to the child.

Cursor keys are encoded according to the child's live cursor-key mode. In application-cursor mode, unmodified cursor keys are encoded with `SS3` (`ESC O A` for Up); modified cursor keys are encoded with `CSI`. Function keys, modified navigation such as `Alt+Left`, and standard `Ctrl` combinations are also supported.

`Ctrl-\` is the physical chord. The same chord may be reported by Crossterm as `Ctrl-4`; both representations are accepted.

Press `Ctrl-]` to attach to the [flagship](#the-flagship), then again to return to your previous task or the dashboard. As with `Ctrl-\`, you cannot send this key combination to a child: use another binding for tag-jump in `vim` or character search in readline. Both `Ctrl-]` and `Ctrl-5` are accepted; the latter is the Crossterm representation of the legacy encoding.

#### Modified keys, paste, and mouse input

These inputs cannot all be forwarded byte-for-byte. Their encoding and destination depend on the terminal and the attached child's modes.

Press Shift+Enter or Alt+Enter to send `ESC CR` rather than plain `CR`. Without terminal support for reporting modified keys, Shift+Enter cannot be distinguished from Enter and is forwarded as plain `CR`.

Pasted text is sent as one message. For bracketed-paste-aware children, paste markers are added and embedded terminators removed. Otherwise, line endings are converted to `CR`. Control characters are stripped before insertion into `fleetcom` text fields.

Mouse events are routed according to the child's reported modes. Clicks, drags, releases, and wheel events are forwarded in the negotiated encoding when mouse reporting is enabled. For a full-screen child without mouse reporting, use the wheel through alternate-scroll mode when enabled.

Selection depends on who owns mouse input. With `fleetcom` mouse capture, drag with the left button to select child-screen text on inline screens, in full-screen programs that disable alternate scroll, and in scrollback. While scrollback is visible, mouse capture is retained and mouse events are never forwarded to the child. Release to copy the highlighted span to the system clipboard via OSC 52. The status-bar notice is `copied N chars`. Trailing padding is trimmed from each selected row, and concealed (SGR 8) cells are copied as the blanks shown on screen.

Terminal-native selection remains available under capture through the terminal's override modifier, typically Shift. Use this modifier to select across the terminal's entire view, including `fleetcom`'s chrome. On the dashboard, in peek, and in full-screen programs using alternate scroll, drag selection is handled directly by the terminal.

Attached children do not receive kitty keyboard-protocol or application-keypad sequences. Keypad digits are sent as their normal characters.

#### Scrollback

By default, 2,000 lines of scrollback are retained per task. Set `--scrollback <lines>` or `FLEETCOM_SCROLLBACK` to override the depth; prefer the flag when both are set. Values are capped at 100,000 lines. Set `0` to disable scrollback. An unparsable environment value is treated as the default without failing startup.

The depth is configured at supervisor startup: for a `--foreground` run or a daemon started by the current invocation. To change the depth of an existing daemon, stop it with `fleetcom --kill` first.

While attached to an inline child, scroll up over its output or press `Shift+PageUp` to enter scrollback. Use `Ctrl+PageUp` or `Alt+PageUp` if Shift is intercepted by the terminal. Read the current offset in the status bar as `[scroll ↑N]`.

In scrollback, use the wheel to scroll by three lines, `PageUp`/`PageDown` by pages, `↑`/`↓` by one line, or `Home` to reach the oldest retained row. Drag with the left button to select displayed history; release to copy it using the same trimming and concealment rules as live-screen selection. An active drag is canceled on scroll.

Press `Esc`, `Enter`, `q`, or `End`, or scroll to the bottom, to return to live output. Type to return to live output and send the key to the child; press `Ctrl-\` to background the task as usual. An active drag is canceled on leaving scrollback. The view is reset on detach or task switch.

#### Destroying tasks

Press uppercase `X` to kill a running task or remove a finished or stopped one. On removal of a finished task, remaining processes in its process group are also terminated: `TERM`, then `KILL` after two seconds. A stopped task has no process group to sweep. Lowercase `x` and `Ctrl-X` are unbound.

#### Rerunning tasks

Press `r` to rerun a finished task or start a stopped one: a task restored from a [session](sessions.md) that had finished when the file was written. Until you start a stopped task, there is no process or output to view in attach or peek. Kill a running task before rerunning it; pressing `r` while it is running has no effect.

On rerun, start the replacement in the same directory with the requesting client's environment. For a literal task, run the exact command text again. For a managed agent, resolve the binary on the current `PATH` and resume the captured conversation when an ID is known; see [agent session resume](agent-resume.md). For a stopped managed agent, resume its stored session ID. Binary lookup is deferred until you press `r`, so you can load the session without the agent installed.

On rerun, the task's ID, `◆` tag, group, name, and spawn order are preserved; its clock and screen are reset. Under lifecycle sorting, the restarted task may be listed in another section. You can also rerun inside peek without closing the overlay.

#### Upgrading agents

Press uppercase `U` on an [upgradable](#status-glyphs) (`↑`) managed agent to move it onto the new binary without leaving its conversation. `fleetcom` sends `TERM` to the run, and once it exits, starts the binary now on the launch `PATH` in its place. The conversation is resumed if the run had one: it was launched to resume one, the agent has reported a turn, or, for claude and omp, you opened an existing conversation in it. Otherwise the agent starts fresh. As with rerun, the task's ID, `◆` tag, group, and name are preserved, and so is its `⚑` flagship mark. The exit itself is never shown; read `upgraded <agent>` on the status line once the new run starts. You can also upgrade inside peek and watch the agent return.

`U` is refused, with the reason on the status line, for a task that is not upgradable, an agent that reports a turn in progress (`●`) or is waiting on you (`blocked`: an approval or a question), and an agent whose conversation has no known session ID. Press `U` again once the agent is idle. `fleetcom` doesn't detect background work that an agent left running at rest, so check peek first: that work is terminated with the agent, exactly as with `X` then `r`. The `↑` mark is rechecked against the launch `PATH` when you press `U`; if the new binary is gone, or the binary the run started is back, `U` is refused and the mark is cleared. To restart the agent regardless, press `X`, then `r` once the task has finished. If you kill or remove a task while its upgrade is pending, the upgrade is canceled and the task stays finished. If the new run cannot start, the task is left finished with the reason on the status line; press `r` to retry with the same conversation.

#### Disconnecting and quitting

Input meaning depends on the active surface. From the dashboard, press `q` or `Ctrl-C` to disconnect. A daemon and its tasks continue running, so you can reconnect with `fleetcom`. Under `--foreground`, the in-process core exits with the client and its tasks are terminated. While attached, `Ctrl-C` belongs to the child. In prompts and pickers, press `Esc` to cancel without disconnecting.

Press uppercase `Q` to stop the daemon and terminate each task's process group: `TERM` first, then `KILL` after one shared two-second grace period. Exited leaders remain unreaped until escalation so `TERM`-ignoring descendants in their groups still receive `KILL`. For a nonempty fleet, shutdown is delayed by the grace period even when all listed tasks have finished or exited on `TERM`; with no tasks left to clean up, shutdown is immediate. Original escalation timers are retained for tasks already terminating. Processes that have moved into another group or session are outside this sweep.

### Task organization

#### Grouping and tagging

Press `s` to cycle through state, dir, and custom grouping. In the header strip `by state · dir · custom`, the active mode is bold and the rest dim. To its left, read one tally per [status glyph](#status-glyphs) in the order `●`, `✻`, `∙`, `✓`, `✗`, each as `<glyph> <n>`, for example `● 3  ✻ 1  ∙ 27  ✓ 3  ✗ 1`. Each row is counted under the glyph it shows, so an agent working through a quiet spell is counted under `●`, not `∙`. Glyphs with no rows are omitted. Stopped rows have a blank glyph, so their count follows in words as ` · N stopped`, or alone as `N stopped`, only while at least one stopped task is listed. Upgradable rows are counted last as `↑ N`, set apart by a wider gap because each is also counted under its glyph, and omitted at zero. With no tasks, no tallies are shown.

- By state: In use / Running / Idle / Completed. After 10 s without output, a running task is grouped under Idle. Completed tasks are grouped in one section, with exit status marked `✓`/`✗`. Stopped tasks are placed in Completed as well, with a blank glyph and a blank age cell: no process has run under the row, so there is no launch, output, or exit time to measure from.
- By dir: one section per working directory; the invocation directory first, then the remaining labels sorted without regard to case.
- By custom group: one section per group name, sorted without regard to case, with Unassigned last. Fresh spawns remain unassigned unless they inherit a group, and the Unassigned section exists only while it has a member.

Dashboard section labels and within-section directory tiebreaks use the same case-insensitive order. Names that differ only by case are sorted next to each other in a deterministic order. Group identity remains case-sensitive, so `API` and `api` stay separate sections.

Groups belong to task state: an assignment survives client detach and rerun (`r`), and switching grouping modes does not modify it. Press `g` to reassign the selected task through the [group picker](#the-g-group-picker).

Press `m` to toggle the "in use" tag, marked `◆`. In state mode, tagged tasks form the In use section at the top. In custom mode, tagged tasks are placed at the top of their existing groups rather than in a global section. Within a dir or custom section, tasks are sorted as tagged, live, then completed or stopped; each class is then sorted by directory and spawn order. Idle state does not affect row order in these modes, so quiet tasks are kept in place and marked `∙`. In state mode, quiet tasks are moved from Running to Idle.

Press `M` to select the next tagged task in dashboard order, wrapping after the last. With no tagged tasks, the selection is unchanged; with one, that task is selected.

Press `'` to number the first ten tagged tasks in dashboard order. Look for `1`–`9`, then `0`, in place of `◆`. For tagged tasks past the tenth, look for `◆` as usual.

Press an unmodified digit to select and attach to its assigned task. Use the assignments from the moment you pressed `'`, even after a reorder or when the target row is off screen. Press `Ctrl-C` to disconnect or any other non-jump key to cancel. If you pressed `'` in peek, cancel to return to peek.

In custom mode only, a new command is assigned the selected task's group, through both `n` and the `@` picker. The destination is shown in the spawn prompt as `❯ dir ▸ group ▸ command`, each segment present only when it applies: the dir segment for a non-default directory, the group segment when a group will be inherited. New tasks are unassigned in state and dir modes. In dir mode, `n` instead opens in the selected task's directory; the `@` picker is unaffected.

#### The flagship

Press `]` to mark the selected task as the flagship, shown as `⚑`; press it again to clear the mark. You can mark only one task at a time. Select another task and press `]` to move the mark. Finished and stopped tasks cannot be marked. Sorting is unchanged.

Press `Ctrl-]` from the dashboard, peek, or an attached task to attach to the flagship, and again to go back:

- From an attached task: back to that task, even if it has finished since. If it was removed, back to the dashboard.
- From the dashboard or peek: back to the dashboard, with the selection on the same row. Peek is not reopened.

After attaching to the flagship with `Enter`, press `Ctrl-]` to return to the dashboard.

You keep tags set with `m` after task completion, but lose the flagship mark on completion or removal. Save and load [sessions](sessions.md) to preserve and restore both marks. You can also recover both marks from automatic snapshots. When loading with a current flagship, you keep that mark. A stored flagship on a stopped entry is not restored.

#### Renaming

Press `R` to rename the selected task, starting with its current name. Press `Enter` to save, or `Esc` to cancel. Leave the field empty to clear the name and display the command again. Use lowercase `r` to rerun.

For a named task, the name is displayed in place of the command in the dashboard row and peek title. In the attached status bar, both are displayed as `name · command`.

The daemon removes control characters and surrounding whitespace from display names, then limits them to 64 characters. An empty result means no name. Unlike groups, `Unassigned` is a legal display name; the label is reserved only in the [group picker](#the-g-group-picker).

## The `n` spawn prompt

Press `n` to open the spawn prompt in the invocation directory, or pick a directory first with `@`. On the Command page, enter text to run unchanged through your shell. Press `Tab` or `Shift-Tab` for the Agent page, where the supported CLIs found on the launch `PATH` are listed in a fixed order. Select an agent and press `Enter` to start a managed task, with argv and capture configured by `fleetcom`; see [agent session resume](agent-resume.md).

Type a case-insensitive substring of a program name to filter the list: for example, `x` to find `codex`. The first match is highlighted. Use `↑`/`↓` to select, `Enter` to launch in the prompt's directory and group, or `Esc` to cancel. If nothing matches, the missing supported agents are listed in the prompt.

Your command and filter text are preserved separately across page changes. Each time you open the prompt, the filter is cleared, so you can press `Tab` to view the full agent list. With no agents found, `Tab` is unbound and omitted from the hint.

## The `@` directory picker

Press `@` to open the directory picker: a bottom panel with a path field and matching directories. Use `Enter` according to the selected row type:

- Resolved path: run the command in that directory (`Enter`). Row 0 is always this row, so the list is never empty.
- Current task directories: press `Enter` to run there, or `Tab`/`→` to browse into them. These rows precede subdirectories.
- Subdirectories of the resolved path: press `Enter` or `Tab`/`→` to descend into one.

Typing filters both lists under different rules. A subdirectory matches the fragment as a case-insensitive prefix. A current task directory matches a case-insensitive substring of its final path component: type `log` to find `~/Documents/Code/Rust/Logria`, or `crab` to find both `crabapple` and `crabstep`. Parent components do not participate, so `doc` does not match every directory under `~/Documents/`.

Once the field contains `/`, current task directory rows are omitted; only the resolved path and matching subdirectories are shown. Without `/`, a current task directory that is also a matching subdirectory appears once, with the current task row behavior.

Press `Backspace` to delete one character, `↑`/`↓` to move the highlight, or `Esc` to cancel. Matches are refreshed on each input. Use `←`/`→` to move the caret within the typed path (`→` to descend only at the end), and `Ctrl-A`/`Ctrl-E` (or `Home`/`End`) to jump to either end. Use the same caret keys in every `fleetcom` text field.

## The `/` find palette

Press `/` to find tasks in a bottom panel. Each row is formatted as `<glyph> <label> · <section>`: the status glyph, display name (or command when unnamed), and current section. Leave the query empty to list the whole fleet in dashboard order. The palette is unavailable with no tasks.

Matching checks case-insensitive substrings in the name, command, and group. For example, type `eep` to find `sleep 5`. A display name adds a searchable field without replacing the command, so a task named `api tests` can still match `cargo`.

The working directory is not a match field.

Press `Enter` to select the highlighted task on the dashboard and close the panel without attaching. Press `Enter` again from the dashboard to attach, or `Space` to peek. With no matches, the panel is left open on `Enter`. Use `↑`/`↓` to move the highlight, or `Esc` to close without changing the selection.

## The `g` group picker

Select a task and press `g` to open a bottom panel with a typed-name field and matching rows. Row 0 is always Unassigned, so the list is never empty. Existing group names follow in case-insensitive order and are filtered by case-insensitive prefix. The task's current group is marked `(current)`.

Press `Enter` to apply the action listed in the hint for the highlighted row:

- The Unassigned row: clear the task back to unassigned (`enter clear`).
- An existing group: assign it (`enter assign`).
- Typed text matching no existing group: create that group and assign it (`enter create`).

Use `↑`/`↓` to move the highlight; press `Esc` to cancel without changing anything.

The daemon normalizes group names from the picker or a [session](sessions.md) file: it removes control characters and surrounding whitespace, then caps the result at 64 characters. An empty result or the exact name `Unassigned` means no group, preventing a user-defined name from colliding with the reserved section. Comparison remains case-sensitive, so `unassigned` is a valid group name.

## The `o` session picker

Press `o` to list saved [sessions](sessions.md), sorted by name ignoring case. Use `↑`/`↓` to move the highlight, `Enter` to load, or `Esc` to cancel. When [recovery snapshots](sessions.md#recovery) are available, press `Tab` (or `Shift-Tab`) to switch to them, then `Tab` again to return to saved sessions. A separate highlight is retained for each list. With no snapshots, `Tab` is unbound and omitted from the hint.

A recovery row is formatted as `<age> ago · <tasks> task(s) · <label>`: the file's age, its command count, and its stored label (normally `autosaved <timestamp>`). Press `Enter` to load the highlighted snapshot. A load confirmation and reminder to save are displayed in the status line. Press `w` to save the recovered fleet as a named session.

## The `?` guide

Use the two dashboard hints for common actions: `↑↓ select · enter attach · space peek · ? guide` and `❯ n run · @ dir · / find · s sort`. Press `?` for the expanded reference, including dashboard actions and the attached-mode background and flagship chords. With a flagship marked, look for `· Ctrl-] flagship` at the end of the first hint.

Bindings are grouped by purpose in a centered, non-scrolling box. Press `?`, `Esc`, or `q` to return to the dashboard, or `Ctrl-C` to disconnect. Other keys are ignored.

`?` is Shift-`/`. Both event forms are accepted for this binding: `?`, or `/` with Shift. Press unmodified `/` for the [find palette](#the--find-palette).

Bindings are arranged in two columns. The guide ends with a glyph legend under Glyphs, worded as in [Status glyphs](#status-glyphs). At limited height, group headers are omitted first, then the legend as a whole, then excess key entries are clipped and counted as `+N more` on the bottom border. At narrow widths, each row is clipped to the box width.

## Peek

Use peek to view the last screenful of the selected task in a centered box over the dashboard. Press `↑`/`↓` (or `k`/`j`) to switch tasks, `Enter` to attach, `r` to rerun a finished task or start a stopped one, or `U` to [upgrade](#upgrading-agents) an upgradable agent. Press `Space`, `Esc`, or `q` to close peek. Press `'` to [jump to a tagged task by number](#task-organization).

For an [upgradable](#status-glyphs) task, read `upgrade available` in the footer just before the `preview:` segment, and press `U` to upgrade it without closing peek.

Read the source of the row's dashboard preview in the footer's `preview:` segment: `floor` (the last non-blank row of the live screen), `marker` (a full-screen program with no usable title), `title` (the child's window title), or `anchor/<rule>` (a recognized agent status, tagged with its matcher). On the alternate screen, expect any current title, normalized when its format is recognized. On the primary screen, expect a retained title only when recognized and normalized by the task's agent adapter; otherwise, expect `floor`. For screen matches, look for rules such as `claude:spinner` or `codex:approval-menu`. For OSC 7501 reports, look for `osc7501:working`, `osc7501:blocked`, `osc7501:done`, `osc7501:idle`, or `osc7501:error`. Give reported status precedence over every screen match; without a message in the report, use preview text from the next qualifying source.

## Attached

Interact with the task in the terminal. The status bar is formatted as `[attached] <command>    Ctrl-\ background`, or `[attached] <name> · <command>` for a named task. When you can navigate with `Ctrl-]`, look for `· Ctrl-] flagship`, `· Ctrl-] back to <task>`, or `· Ctrl-] back to dashboard` in the hint. Long titles are shortened with `…` to leave room for the hints. Press `Ctrl-\` to return to the dashboard. Other supported input is normally forwarded to the child; navigation keys are reserved in [scrollback](#scrollback).

## Connection loss

On connection loss, the task list is cleared because the snapshot can no longer be verified. In daemon-backed mode, press `r` to reconnect or `q` to quit. A `--foreground` core has no external process to reconnect to, so only quit remains available.
