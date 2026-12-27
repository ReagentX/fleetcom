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

## Agent activity

An agent can keep working while its PTY is quiet, so an active turn is marked `●` regardless of output timing. `fleetcom` determines agent activity from one of two sources:

- **OSC 7501 reports,** for `claude`, `codex`, `omp`, `agy`, and, outside Terminal.app and tmux, `grok`.
- **The CLI's spinner row or title frame,** otherwise.

The same activity indicators are available for hand-typed commands and Agent-page launches.

## Dashboard previews

`fleetcom` resolves preview text independently of activity grouping.

**Demotion hold.** To avoid repaint flicker, after losing a stronger source, `fleetcom` retains the previous preview for 600 ms before displaying a weaker one. Activity grouping is unchanged during this hold.

**Anchor tier.** `fleetcom` classifies both OSC 7501 reports and screen-derived agent statuses as `anchor`, the top tier, and prefers the report when both are available. After losing a report, it displays any remaining screen-derived status immediately, because both sources have the same rank.

**Reported status.** `fleetcom` sets `●` from the reported state and uses the report's message as preview text, with two exceptions: it prefixes an `error` message with `error:`, and it ignores the message of an `idle` report. Without a message:

- For `blocked` and `error` reports, it shows a generic label, such as `awaiting approval` or `error`.
- For other states, it takes the text of a recognized turn in progress on the screen, then the reported conversation title, then any other text from the screen.

Of the supported agents, only `agy` reports a title for its main conversation.

`fleetcom` reads Claude's on-disk registry only for the session ID.
