# How it works

## One PTY per command

`fleetcom` executes each command in its own pseudo-terminal, emulated with `alacritty_terminal`. The emulator answers cursor-position and device-attribute queries, renders `?2026` synchronized updates as whole frames, and reflows history after a resize. The dashboard preview, peek overlay, and attached view all read the same emulated screen grid, so terminal state survives changes between views, including for full-screen programs such as `vim` and `htop`. Backgrounding changes client focus without notifying the child.

## Input fidelity

The child's reported terminal modes determine how `fleetcom` encodes attached input. It encodes modified Enter as `ESC CR` when the terminal reports the modifier, adds bracketed-paste markers only when the child enables them, and forwards mouse events only under a requested mouse protocol. Alternate-scroll input reaches full-screen children only with DECSET 1007 enabled; otherwise, wheel events are suppressed.

Each task retains 2,000 lines of scrollback by default; you can configure the depth at supervisor startup. For inline children, scroll up or press `Shift+PageUp` to enter history. Use paging keys to navigate, then `Esc` or ordinary input to return to live output. See [`commands.md`](commands.md) for exact routing rules.

## One activity window for grouping

Group tasks by state (In use / Running / Idle / Completed), working directory, or names assigned with `g`. After 10 s without PTY output, Fleetcom marks a running task Idle, changes its glyph from `✻` to `∙`, and moves its row under Idle on the same state-grouped refresh. Fleetcom preserves row order within directory and custom sections. When Fleetcom receives output every 1–2 s from a task such as `top`, it keeps that task under Running with `✻`.

An agent may keep working while its PTY is quiet. Look for `●` during an active turn regardless of output timing. For claude, codex, omp, and grok outside Terminal.app and tmux, determine activity from OSC 7501 reports. For other agents, use the CLI's spinner row or title frame. Use either hand-typed commands or Agent-page launches for the same activity indicators.

Resolve preview text independently of activity grouping. To avoid repaint flicker, retain the previous preview for 600 ms after losing a stronger source before displaying a weaker one. Keep activity grouping unchanged during this hold. Classify both OSC 7501 reports and screen-derived agent statuses as `anchor`, the top tier, and prefer the report when both are available. Determine `●` from reported status; use the report's message as preview text, or consult the screen for text when no message is available. After losing a report, display any remaining screen-derived status immediately: both sources have the same rank. Read Claude's on-disk registry only for the session ID.
