# How it works

## One PTY per command

`fleetcom` executes each command in its own pseudo-terminal, emulated with `alacritty_terminal`. The emulator:

- answers cursor-position and device-attribute queries,
- renders `?2026` synchronized updates as whole frames, and
- reflows history after a resize.

The dashboard preview, peek overlay, and attached view all read the same emulated screen grid, so terminal state survives changes between views, including for full-screen programs such as `vim` and `htop`. Backgrounding a task changes the client's focus without notifying the child.

## Input fidelity

`fleetcom` encodes attached input according to the terminal modes the child reports:

- **Modified Enter:** encoded as `ESC CR` when your terminal reports the modifier.
- **Paste:** bracketed-paste markers are added only when the child enables them.
- **Mouse:** events are forwarded only when the child requests a mouse protocol.
- **Alternate scroll:** without a mouse protocol, a full-screen child receives wheel input only with DECSET 1007 enabled. Otherwise, wheel events are suppressed.

Each task retains 2,000 lines of scrollback by default; you can configure the depth at supervisor startup. For inline children, scroll up or press `Shift+PageUp` to enter history. Use paging keys to navigate, then `Esc` or ordinary input to return to live output. See [`commands.md`](commands.md) for exact routing rules.

## One activity window for grouping

Group tasks by state (In use / Running / Idle / Completed), working directory, or names assigned with `g`.

When a running task produces no PTY output for 10 s, `fleetcom` marks it Idle and changes its glyph from `✻` to `∙`. In state grouping, `fleetcom` moves its row under Idle on the same refresh. Within directory and custom sections, row order is preserved. A task such as `top`, with output every 1–2 s, stays under Running with `✻`.

When you resize your terminal, we resize each task's PTY. For 1 s after each resize, we treat any output we receive from an idle task as a redraw. You see the updated screen, but we keep the task Idle without resetting its age. For active tasks, we count all output because we can't distinguish a redraw from work in progress.

## Agent activity

You can go several seconds without seeing any PTY output during an active turn. To distinguish an active turn (`●`) from an idle agent, we check two sources in order.

1. We use **OSC 7501 reports** for `claude`, `codex`, `omp`, and `agy`. Outside Terminal.app and tmux, we also use them for `grok`.
2. Without a report, we look for a **spinner row or title frame**.

The same activity indicators are available for hand-typed commands and Agent-page launches.

## Dashboard previews

`fleetcom` resolves preview text independently of activity grouping.

**Demotion hold.** To avoid repaint flicker, after losing a stronger source, `fleetcom` retains the previous preview for 600 ms before displaying a weaker one. Activity grouping is unchanged during this hold.

**Anchor tier.** `fleetcom` classifies both OSC 7501 reports and screen-derived agent statuses as `anchor`, the top tier, and prefers the report when both are available. After losing a report, it displays any remaining screen-derived status immediately, because both sources have the same rank.

**Reported status.** We use the reported state to decide whether to display `●` and the reported message for the preview. We prefix an `error` message with `error:` and ignore any `idle` message.

- For `blocked` or `error` without a message, we display a generic label such as `awaiting approval` or `error`.
- For `idle`, and for `working` or `done` without a message, we prefer the current step on screen to the reported conversation title. Without either, we use the next qualifying screen preview.

Among supported agents, we receive an OSC 7501 title for the main conversation only from `agy`.

`fleetcom` reads Claude's on-disk registry only for the session ID.
