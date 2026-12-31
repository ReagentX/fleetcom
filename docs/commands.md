# Commands

Choose the operating mode with launch arguments. Use keys to control the dashboard, pickers, and attached PTY. `q`, `Q`, and `Ctrl-C` mean different things on each surface.

## Invocation

| Invocation | Effect |
| -- | -- |
| `fleetcom` | Connect to the daemon (autostarting it if needed) and open the dashboard |
| `fleetcom <session>` | Load a saved [session](sessions.md) at startup, then open the dashboard |
| `fleetcom --foreground` | Run the core in-process, with no daemon; tasks are terminated when you quit |
| `fleetcom --scrollback <lines>` | Set per-task scrollback depth (default 2,000, max 100,000); see [Scrollback](#scrollback) |
| `fleetcom --kill` | Stop the daemon and kill every task it owns. Available even while another client is attached: shutdown is requested by signal, without waiting for the socket |
| `fleetcom --help` / `-h` | Print usage and exit |
| `fleetcom --version` / `-V` | Print the version and exit |

To load a session, pass a single session name without a leading `-`. We use the first positional argument as the name and reject a second one.

You don't need to pass the internal flags. We use `--daemon` to start the daemon automatically when needed, `--codex-notify-v1` in the [Codex notifier](agent-resume.md#codex), and `--agy-state-v1` in the [agy title command](agent-resume.md#agy).

## Dashboard

| Key | Command |
| -- | -- |
| `↑` `↓` / `k` `j` | Move the selection |
| `Tab` / `Shift-Tab` | Jump the selection to the next / previous section |
| `Enter` | Attach to the selected task |
| `Space` | Peek at the selected task |
| `n` | New command or agent in the invocation directory, or, in directory grouping, in the selected task's directory (through the [spawn prompt](#the-n-spawn-prompt)) |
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
| `r` | Rerun a finished task or start a stopped one; for a managed agent, resume the conversation |
| `U` | [Upgrade](#upgrading-agents) an agent at rest marked `↑` and resume its conversation if it has one |
| `X` | Kill a running task (`TERM`, then `KILL` after 2 s), or remove a finished or stopped one |
| `w` | Save the current tasks as a session |
| `o` | Load a saved session or a recovery snapshot (through the [session picker](#the-o-session-picker)) |
| `?` | Open the [guide](#the--guide) for the key reference and glyph legend |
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
| `✗` | Failed with a nonzero exit status |
| ` ` | Stopped: restored from a [session](sessions.md) and not yet started |
| `◆` | Tagged "in use" |
| `⚑` | The [flagship](#the-flagship) |
| `↑` | Upgradable: `fleetcom` found a different executable on the launch `PATH` for this live managed task. Press `U` to [upgrade](#upgrading-agents), or use the new executable on the next [rerun](#rerunning-tasks) |

Marks are shown in the row's two leading columns, aligned left, with `◆` before `⚑`. `↑` is shown immediately before the age, as in `↑ 4m`.

When you run an agent, look for `●` during an active turn, and read the preview to see what a blocked agent needs, such as `awaiting approval`. Both indicators are available for hand-typed commands and Agent-page launches. Launch from the Agent page to add session resume on rerun.

After 10 seconds without output, `fleetcom` moves the task under Idle. It shows `∙`, or `●` if the agent's CLI reports an active turn.

### Input and task lifecycle

#### Peek vs. attach

Press `Space` to peek at the selected task's live screen in a read-only overlay. Use `↑`/`↓` to move between tasks; press `Space`, `Esc`, or `q` to close. From the dashboard or peek, press `Enter` to attach and send input to the task's PTY. Terminal state and cursor position are preserved for full-screen programs such as `vim` and `htop`.

#### Attach and background

While attached, `fleetcom` sends your terminal input to the child. Press `Ctrl-\` to return to the dashboard. Other supported keys, including `Ctrl-C`, `Ctrl-Z`, and `Ctrl-D`, are forwarded to the child.

`fleetcom` encodes cursor keys according to the child's live cursor-key mode. In application-cursor mode, unmodified cursor keys are encoded with `SS3` (`ESC O A` for Up) and modified cursor keys with `CSI`. Function keys, modified navigation such as `Alt+Left`, and standard `Ctrl` combinations are also supported.

`Ctrl-\` is the physical chord. Crossterm may report the same chord as `Ctrl-4`, so both representations are accepted.

Press `Ctrl-]` to attach to the [flagship](#the-flagship), then again to return to your previous task or the dashboard. As with `Ctrl-\`, you cannot send this key combination to a child: use another binding for tag-jump in `vim` or character search in readline. Both `Ctrl-]` and `Ctrl-5` are accepted; the latter is the Crossterm representation of the legacy encoding.

#### Modified keys, paste, and mouse input

These inputs cannot all be forwarded byte-for-byte. Their encoding and destination depend on your terminal and the attached child's modes.

**Modified Enter.** Press Shift+Enter or Alt+Enter to send `ESC CR` rather than plain `CR`. Without terminal support for reporting modified keys, Shift+Enter cannot be distinguished from Enter and is forwarded as plain `CR`.

**Paste.** Pasted text is sent as one message. For bracketed-paste-aware children, `fleetcom` adds paste markers and removes embedded terminators. Otherwise, it converts line endings to `CR`. Control characters are stripped before insertion into `fleetcom` text fields.

**Mouse.** Events are routed according to the child's reported modes. When mouse reporting is enabled, clicks, drags, releases, and wheel events are forwarded in the negotiated encoding. For a full-screen child without mouse reporting, use the wheel through alternate-scroll mode when enabled.

**Selection.** Selection depends on who owns mouse input.

While `fleetcom` captures the mouse, drag with the left button to select child-screen text on inline screens, in full-screen programs that disable alternate scroll, and in scrollback. While scrollback is visible, mouse capture is retained, and mouse events are never forwarded to the child. Release to copy the highlighted span to the system clipboard via OSC 52. The status-bar notice is `copied N chars`. Trailing padding is trimmed from each selected row, and concealed (SGR 8) cells are copied as the blanks shown on screen.

Terminal-native selection remains available under capture through your terminal's override modifier, typically Shift. Use this modifier to select across the terminal's entire view, including `fleetcom`'s chrome. On the dashboard, in peek, and in full-screen programs using alternate scroll, the terminal handles drag selection directly.

Attached children do not receive kitty keyboard-protocol or application-keypad sequences. Keypad digits are sent as their normal characters.

#### Scrollback

By default, 2,000 lines of scrollback are retained per task. Set `--scrollback <lines>` or `FLEETCOM_SCROLLBACK` to override the depth; when both are set, `fleetcom` uses the flag. Values are capped at 100,000 lines. Set `0` to disable scrollback. An unparsable environment value is treated as the default, without failing startup.

The depth is configured at supervisor startup: for a `--foreground` run, or for a daemon started by the current invocation. To change the depth of an existing daemon, stop it with `fleetcom --kill` first.

While attached to an inline child, scroll up over its output or press `Shift+PageUp` to enter scrollback. If your terminal intercepts Shift, use `Ctrl+PageUp` or `Alt+PageUp`. The current offset is shown in the status bar as `[scroll ↑N]`.

| In scrollback | Action |
| -- | -- |
| Wheel | Scroll by three lines |
| `PageUp` / `PageDown` | Scroll by pages |
| `↑` / `↓` | Scroll by one line |
| `Home` | Go to the oldest retained row |
| Left-button drag | Select displayed history; release to copy it, with the same trimming and concealment rules as live-screen selection |
| `Esc`, `Enter`, `q`, `End`, or scroll to the bottom | Return to live output |
| `Ctrl-\` | Background the task, as usual |
| Any other key except `Ctrl-]` | Return to live output and send the key to the child |

An active drag is canceled when you scroll or leave scrollback. The view is reset on detach or task switch.

#### Destroying tasks

Press uppercase `X` to kill a running task or remove a finished or stopped one. When you remove a finished task, `fleetcom` also terminates any processes remaining in its process group: `TERM`, then `KILL` after two seconds. A stopped task has no process group to sweep. Lowercase `x` and `Ctrl-X` are unbound.

#### Rerunning tasks

Press `r` to rerun a finished task or start a stopped one. A stopped task is one restored from a [session](sessions.md) that had finished when the file was written. Until you start a stopped task, there is no process or output to view in attach or peek. Pressing `r` on a running task has no effect; kill it first.

On rerun, `fleetcom` starts the replacement in the same directory with the requesting client's environment:

- **Literal task:** `fleetcom` runs the exact command text again.
- **Managed agent:** We look up the binary on your current `PATH` and try to resume the conversation by ID. You start fresh if we have no ID or if we [discard a Claude ID](agent-resume.md#missing-transcripts).
- **Stopped managed agent:** `fleetcom` resumes its stored session ID. Binary lookup is deferred until you press `r`, so you can load the session without the agent installed.

On rerun, the task's ID, `◆` tag, group, name, and spawn order are preserved, and its clock and screen are reset. Under lifecycle sorting, the restarted task may be listed in another section. You can also rerun from peek without closing the overlay.

#### Upgrading agents

Press uppercase `U` to upgrade a managed agent marked [`↑`](#status-glyphs). `fleetcom` sends `TERM` to the agent, waits for it to exit, and relaunches it with the binary now on the launch `PATH`.

`fleetcom` resumes the conversation if any of these is true:

- you launched the agent with a session ID to resume,
- the agent has reported a turn, or
- you opened an existing conversation in Claude, omp, or agy during this run.

Otherwise, `fleetcom` starts a fresh conversation.

The task's ID, `◆` tag, group, name, and `⚑` flagship mark are preserved, and the old process's exit is not displayed. Look for `upgraded <agent>` on the status line after relaunch. You can also upgrade from peek and watch the agent return there.

To upgrade, select a managed task marked `↑` and wait until the agent is at rest. If `fleetcom` refuses an upgrade, read the reason on the status line. Reasons include:

- **The agent is in a turn (`●`) or waiting for an approval or answer (`blocked`).** Press `U` again once it is idle.
- **`fleetcom` knows the agent has a conversation but has no session ID for it.**
- **No different, runnable binary is found.** Before terminating the agent, `fleetcom` checks the launch `PATH` again. If it finds the original binary or no runnable replacement, it refuses the upgrade and clears `↑`. To force a restart, press `X`, wait for the agent to exit, then press `r`.

Check peek for background work before upgrading. `fleetcom` checks the agent's reported activity for upgrade eligibility, so it can terminate background work even when the agent appears idle, just as with `X` followed by `r`.

Kill or remove the task to cancel a pending upgrade. If `fleetcom` cannot relaunch the agent, it leaves the task finished and reports the reason on the status line. Press `r` to retry with the same conversation.

#### Disconnecting and quitting

The meaning of input depends on the active surface:

- **Dashboard:** press `q` or `Ctrl-C` to disconnect. A daemon and its tasks continue running, so you can reconnect with `fleetcom`. Under `--foreground`, the in-process core exits with the client, and its tasks are terminated.
- **Attached:** `Ctrl-C` belongs to the child.
- **Prompts and pickers:** press `Esc` to cancel without disconnecting.

Press uppercase `Q` to stop the daemon and terminate each task's process group: `TERM` first, then `KILL` after one shared two-second grace period.

- Exited leaders remain unreaped until escalation, so descendants in their groups that ignore `TERM` still receive `KILL`.
- For a nonempty fleet, shutdown is delayed by the grace period even when all listed tasks have finished or exited on `TERM`. With no tasks left to clean up, shutdown is immediate.
- Original escalation timers are retained for tasks already terminating.
- Processes that have moved into another group or session are outside this sweep.

### Task organization

#### Grouping and tagging

Press `s` to cycle through the grouping modes. In the header strip `by state · dir · custom`, look for the active mode in bold.

On narrow terminals, we omit lower-priority items one at a time from the header, the status bar, and the dashboard and Peek footers. In the header, we first shorten the grouping strip to just the active mode, as in `by custom`.

To the left of the strip are nonzero tallies in [status glyph](#status-glyphs) order, as in `● 3  ✻ 1  ∙ 27  ✓ 3  ✗ 1`. `fleetcom` counts each task under the same glyph it draws in the row, so an agent working through a quiet spell is counted under `●`. When you have stopped tasks, ` · N stopped` follows the glyph tallies, or `N stopped` is shown on its own. When you have upgradable tasks, `↑ N` is shown last, after a wider gap; those tasks are also counted under their status glyphs. An empty dashboard has no tallies.

The grouping modes are:

- **By state:** Look for tagged tasks under In use. We group the rest under Running, Idle, or Completed. After more than 10 s without output, we move a running task to Idle. Under Completed, we mark successful exits with `✓` and failures with `✗`. We also list stopped tasks here, but leave the glyph and age blank because we haven't started a process for them.
- **By dir:** one section per working directory: the invocation directory first, then the remaining labels sorted without regard to case.
- **By custom group:** one section per group name, sorted without regard to case, with Unassigned last. Fresh spawns remain unassigned unless they inherit a group, and the Unassigned section exists only while it has a member.

Dashboard section labels and within-section directory tiebreaks use the same case-insensitive order. Names that differ only by case are sorted next to each other in a deterministic order. Group identity remains case-sensitive, so `API` and `api` stay separate sections.

Groups belong to task state: an assignment survives client detach and rerun (`r`), and is not modified when you switch grouping modes. Press `g` to reassign the selected task through the [group picker](#the-g-group-picker).

Press `m` to toggle the "in use" tag, marked `◆`:

- In state mode, tagged tasks form the In use section at the top.
- In custom mode, tagged tasks are placed at the top of their existing groups rather than in a global section.
- Within a dir or custom section, tasks are sorted as tagged, live, then completed or stopped. Each class is then sorted by directory and spawn order.

Idle state does not affect row order in dir and custom modes, so quiet tasks are kept in place and marked `∙`. In state mode, quiet tasks are moved from Running to Idle.

Press `M` to select the next tagged task in dashboard order, wrapping after the last. With no tagged tasks, the selection is unchanged; with one, that task is selected.

Press `'` to number the first ten tagged tasks in dashboard order. The labels `1`–`9`, then `0`, replace `◆`. Tagged tasks past the tenth keep `◆`.

Press an unmodified digit to select and attach to its assigned task. The assignments made when you pressed `'` apply, even after a reorder or when the target row is off screen. Press `Ctrl-C` to disconnect, or any other non-jump key to cancel. If you pressed `'` in peek, cancel to return to peek.

In custom mode only, a new command is assigned the selected task's group, through both `n` and the `@` picker. The destination is shown in the spawn prompt as `❯ dir ▸ group ▸ command`, each segment present only when it applies: the dir segment for a non-default directory, the group segment when a group will be inherited. New tasks are unassigned in state and dir modes. In dir mode, `n` instead opens in the selected task's directory; the `@` picker is unaffected.

#### The flagship

Press `]` to mark the selected task as the flagship, shown as `⚑`; press it again to clear the mark. You can mark only one task at a time. Select another task and press `]` to move the mark. Finished and stopped tasks cannot be marked. Sorting is unchanged.

Press `Ctrl-]` from the dashboard, peek, or an attached task to attach to the flagship, and again to go back:

- From an attached task: back to that task, even if it has finished since. If it was removed, back to the dashboard.
- From the dashboard or peek: back to the dashboard, with the selection on the same row. Peek is not reopened.

After attaching to the flagship with `Enter`, press `Ctrl-]` to return to the dashboard.

You keep tags set with `m` after task completion, but you lose the flagship mark on completion or removal. Save and load [sessions](sessions.md) to preserve and restore both marks. You can also recover both marks from automatic snapshots. When you load with a current flagship, you keep that mark. A stored flagship on a stopped entry is not restored.

#### Renaming

Press `R` to rename the selected task, starting with its current name. Press `Enter` to save, or `Esc` to cancel. Leave the field empty to clear the name and display the command again. Use lowercase `r` to rerun.

For a named task, the name is displayed in place of the command in the dashboard row and peek title. In the attached status bar, both are displayed as `name · command`.

The daemon removes control characters and surrounding whitespace from display names, then limits them to 64 characters. An empty result means no name. Unlike a group name, `Unassigned` is a legal display name; that label is reserved only in the [group picker](#the-g-group-picker).

## The `n` spawn prompt

Press `n` to open the spawn prompt in the invocation directory (in dir grouping, in the selected task's directory), or pick a directory first with `@`.

- **Command page:** enter text to run unchanged through your shell.
- **Agent page** (`Tab` or `Shift-Tab`): the supported CLIs found on the launch `PATH` are listed in a fixed order. Select an agent and press `Enter` to start a managed task, with argv and capture configured by `fleetcom`; see [agent session resume](agent-resume.md).

Type a case-insensitive substring of a program name to filter the agent list: for example, `x` to find `codex`. The first match is highlighted. Use `↑`/`↓` to select, `Enter` to launch in the prompt's directory and group, or `Esc` to cancel. If nothing matches, the missing supported agents are listed in the prompt.

Your command and filter text are preserved separately across page changes. The filter is cleared each time you open the prompt, so you can press `Tab` to view the full agent list. With no agents found, `Tab` is unbound and omitted from the hint.

## The `@` directory picker

Press `@` to open the directory picker: a bottom panel with a path field and matching directories. The action of `Enter` depends on the selected row type:

| Row | `Enter` | `Tab` / `→` |
| -- | -- | -- |
| Resolved path: always row 0, so the list is never empty | Open the spawn prompt in that directory | No action |
| Current task directories: listed before subdirectories | Open the spawn prompt in that directory | Browse into it |
| Subdirectories of the resolved path | Descend into it | Descend into it |

Typing filters both directory lists, under different rules:

- A subdirectory matches the fragment as a case-insensitive prefix.
- A current task directory matches a case-insensitive substring of its final path component: type `log` to find `~/Documents/Code/Rust/Logria`, or `crab` to find both `crabapple` and `crabstep`. Parent components do not participate, so `doc` does not match every directory under `~/Documents/`.

Once the field contains `/`, current task directory rows are omitted; only the resolved path and matching subdirectories are shown. Without `/`, a current task directory that is also a matching subdirectory appears once, with the current task row behavior.

Press `Backspace` to delete one character, `↑`/`↓` to move the highlight, or `Esc` to cancel. Matches are refreshed on each input. Use `←`/`→` to move the caret within the typed path (`→` to descend only with the caret at the end), and `Ctrl-A`/`Ctrl-E` (or `Home`/`End`) to jump to either end. The same caret keys work in every `fleetcom` text field.

## The `/` find palette

Press `/` to find tasks in a bottom panel. Each row is formatted as `<glyph> <label> · <section>`: the status glyph, the display name (or the command when unnamed), and the current section. Leave the query empty to list the whole fleet in dashboard order. The palette is unavailable with no tasks.

Case-insensitive substrings are matched against the name, command, and group. For example, type `eep` to find `sleep 5`. A display name adds a searchable field without replacing the command, so a task named `api tests` can still match `cargo`. The working directory is not a match field.

Press `Enter` to select the highlighted task on the dashboard and close the panel without attaching. Press `Enter` again from the dashboard to attach, or `Space` to peek. With no matches, the panel is left open on `Enter`. Use `↑`/`↓` to move the highlight, or `Esc` to close without changing the selection.

## The `g` group picker

Select a task and press `g` to open a bottom panel with a typed-name field and matching rows. Row 0 is always Unassigned, so the list is never empty. Existing group names follow in case-insensitive order and are filtered by case-insensitive prefix. The task's current group is marked `(current)`.

Press `Enter` to apply the action listed in the hint for the highlighted row:

| Highlighted row | Action | Hint |
| -- | -- | -- |
| Unassigned | Clear the task back to unassigned | `enter clear` |
| An existing group | Assign it | `enter assign` |
| Typed text matching no existing group | Create that group and assign it | `enter create` |

Use `↑`/`↓` to move the highlight; press `Esc` to cancel without changing anything.

The daemon normalizes group names from the picker or a [session](sessions.md) file: it removes control characters and surrounding whitespace, then caps the result at 64 characters. An empty result or the exact name `Unassigned` means no group, which prevents a user-defined name from colliding with the reserved section. Comparison remains case-sensitive, so `unassigned` is a valid group name.

## The `o` session picker

Press `o` to list saved [sessions](sessions.md), sorted by name ignoring case. Use `↑`/`↓` to move the highlight, `Enter` to load, or `Esc` to cancel. When [recovery snapshots](sessions.md#recovery) are available, press `Tab` (or `Shift-Tab`) to switch to them, then `Tab` again to return to saved sessions. A separate highlight is retained for each list. With no snapshots, `Tab` is unbound and omitted from the hint.

A recovery row is formatted as `<age> ago · <tasks> task(s) · <label>`: the file's age, its command count, and its stored label (normally `autosaved <timestamp>`). Press `Enter` to load the highlighted snapshot. A load confirmation and a reminder to save are displayed in the status line. Press `w` to save the recovered fleet as a named session.

## The `?` guide

Use the dashboard hints `↑↓ select · enter attach · space peek · ? guide` and `❯ n run · @ dir · / find · s sort` for common actions. Press `?` for the expanded key reference, including the attached-mode background and flagship chords. With a flagship marked, `· Ctrl-] flagship` is appended to the `↑↓ select` hint.

The guide is a centered, non-scrolling box with bindings grouped by purpose. Press `?`, `Esc`, or `q` to return to the dashboard, or `Ctrl-C` to disconnect. Other keys are ignored.

`?` is Shift-`/`. Both event forms are accepted for this binding: `?`, or `/` with Shift. Press unmodified `/` for the [find palette](#the--find-palette).

Read the bindings in two columns, and look under Glyphs for the [status glyph legend](#status-glyphs). At limited height, `fleetcom` tries the full guide without headings, then omits the entire legend if it needs more room. If the bindings still need more room, the number of hidden bindings is shown as `+N more` on the bottom border. On a narrow terminal, `fleetcom` clips each row to the box width.

## Peek

Use peek to view the last screenful of the selected task in a centered box over the dashboard.

| Key | Action |
| -- | -- |
| `↑`/`↓` (or `k`/`j`) | Switch tasks |
| `Enter` | Attach |
| `r` | Rerun a finished task or start a stopped one |
| `U` | [Upgrade](#upgrading-agents) an upgradable agent |
| `'` | [Jump to a tagged task by number](#task-organization) |
| `Space`, `Esc`, or `q` | Close peek |

For an [upgradable](#status-glyphs) task, `upgrade available` is shown in the footer just before the `preview:` segment. Press `U` to upgrade the task without closing peek.

The source of the task's dashboard preview is given in the footer's `preview:` segment:

| Source | Meaning |
| -- | -- |
| `floor` | The last non-blank row of the live screen |
| `marker` | A full-screen program with no usable title |
| `title` | The child's window title |
| `anchor/<rule>` | A recognized agent status, tagged with its matcher |

On the alternate screen, expect any current title, normalized when its format is recognized. On the primary screen, expect a retained title only when the task's agent adapter recognizes and normalizes it; otherwise, expect `floor`.

For screen matches, look for rules such as `claude:spinner` or `codex:approval-menu`. For OSC 7501 reports, look for `osc7501:working`, `osc7501:blocked`, `osc7501:done`, `osc7501:idle`, or `osc7501:error`. With a report, expect the reported state even if you see a different status on screen.

For `blocked` or `error` without a message, you'll see a generic label. For `working` or `done` without a message, we look first for a recognizable step in progress on screen, then the reported conversation title, then the next qualifying preview source. For `idle`, we ignore any message and follow the same order. Among supported agents, you'll see an OSC 7501 title for the main conversation only in `agy`.

## Attached

Interact with the task in the terminal. The status bar is formatted as `[attached] <command>    Ctrl-\ background`, or `[attached] <name> · <command>` for a named task. When you can navigate with `Ctrl-]`, the hint also includes `· Ctrl-] flagship`, `· Ctrl-] back to <task>`, or `· Ctrl-] back to dashboard`. Long titles are shortened with `…` to leave room for the hints.

Press `Ctrl-\` to return to the dashboard. Other supported input is normally forwarded to the child; navigation keys are reserved in [scrollback](#scrollback).

## Connection loss

On connection loss, the task list is cleared because the snapshot can no longer be verified. In daemon-backed mode, press `r` to reconnect or `q` to quit. A `--foreground` core has no external process to reconnect to, so only quit remains available.
