# fleetcom Documentation

Use the daemon to supervise live processes, and use session files to save repeatable launch recipes, including whether each task had finished:

- Reconnect to access the daemon's running tasks.
- Load a session to start new processes for its live entries and to restore finished tasks as stopped rows.

Use this guide for installation from source, storage paths, lifecycle details, and a complete first run.

## Index

- [Commands](commands.md): every key and launch flag, including the routing mechanics
- [How it works](how-it-works.md): the PTY emulation, input routing, and activity grouping
- [Sessions](sessions.md): the task recipe format and storage location
- [Agent session resume](agent-resume.md) for `claude`, `codex`, `grok`, `omp`, and `agy`
- [Storage paths](#storage-paths): runtime and session paths
- [First-run walkthrough](#first-run-walkthrough): a first run, start to finish
- [Security](#security): the trust boundary, on-disk state, and what is not protected
- [Operational constraints](#operational-constraints): process and protocol boundaries

## Installation from source

`fleetcom` is Unix-only: it requires PTYs and process-group signals (`killpg`).

From a repository clone:

- `cargo test`: run the test suite
- `cargo build --release`: compile to `target/release/fleetcom`
- `cargo install --path .`: put `fleetcom` on `PATH`

## Storage paths

The runtime directory holds the daemon's socket, lock, and log. The configuration directory holds durable session recipes. `fleetcom` resolves the two paths independently.

### Runtime directory (socket + lock + log)

The runtime directory contains three files:

| File | Contents |
| -- | -- |
| `default.sock` | Client↔daemon traffic |
| `daemon.lock` | The single-instance `flock` and the daemon's PID |
| `daemon.log` | An autostarted daemon's stderr |

The daemon writes its PID to the lock file so that `--kill` can signal it without waiting for the socket. See [Security](#security) for the required permissions and ownership checks.

To find the socket, lock, and log files, use the first matching row.

| Order | Condition | Path |
| -- | -- | -- |
| 1 | `FLEETCOM_RUNTIME_DIR` set | `$FLEETCOM_RUNTIME_DIR` verbatim, or an error for an empty value |
| 2 | Nonempty `XDG_RUNTIME_DIR` | `$XDG_RUNTIME_DIR/fleetcom` |
| 3 | Otherwise | `${TMPDIR:-/tmp}/fleetcom-$uid` |

Set `FLEETCOM_RUNTIME_DIR` to run a separate daemon. Unset it to use the default daemon. We reject an empty value in the default mode and with `--foreground`, `--daemon`, and `--kill`. Otherwise, you could accidentally stop every task in the default daemon by running `--kill` with an empty override.

You can set `XDG_RUNTIME_DIR` on any supported platform. On macOS, you normally have your own `$TMPDIR`. We append your UID to keep your files separate even under a shared `/tmp`.

### Config directory (sessions)

Saved sessions are stored in a `sessions/` subdirectory, as one `.json` file per session with a sanitized name. See [Sessions](sessions.md) for the format.

| Order | Condition | Path |
| -- | -- | -- |
| 1 | Nonempty `FLEETCOM_CONFIG_DIR` | `$FLEETCOM_CONFIG_DIR/sessions` |
| 2 | Linux | `${XDG_CONFIG_HOME:-~/.config}/fleetcom/sessions` |
| 2 | macOS | `~/Library/Application Support/fleetcom/sessions` |

The platform default is [`dirs::config_dir()`](https://docs.rs/dirs/latest/dirs/fn.config_dir.html) joined with `fleetcom`. Missing session directories are created on the first save.

## First-run walkthrough

Follow these steps to go from an empty dashboard to a saved fleet. The frames are layout illustrations, not captured terminal output.

### Start the dashboard

Run `fleetcom` to start the daemon and open an empty dashboard:

```text
  fleetcom      by state · dir · custom

  ❯ n run · @ dir · / find · s sort
  ↑↓ select · enter attach · space peek · ? guide
```

Common dashboard actions are listed in the hints. Press `?` for the expanded key reference.

### Run commands

Press `n`, enter a command, and press `Enter`. The command is started in its own PTY and listed under Running. Repeat the process for a second command:

```text
  fleetcom   ✻ 2      by state · dir · custom

  Running
  ✻ cargo watch -x test       test result: ok. 42 passed         9s
  ✻ npm run dev               VITE v5.0  ready in 312 ms         4s

  ❯ n run · @ dir · / find · s sort
  ↑↓ select · enter attach · space peek · ? guide
```

Read each row from left to right as `marks · glyph · command · latest output · age`. To interpret the age, check the task's state.

- **Running** — Time since launch. After more than 10 seconds without output, we start counting again from the next output.
- **Idle** — Time since the last output, or since launch if we haven't seen any output yet.
- **Completed** — Time since exit.

### Peek and attach

Press `Space` to peek at the selected task's live screen in a read-only box over the dashboard:

```text
  ┌─ cargo watch -x test ───────────────────────────────┐
  │ running 3 tests                                     │
  │ test result: ok. 42 passed; 0 failed                │
  │                                                     │
  └─ space/esc close · enter attach · preview: floor ───┘
```

Press `Enter` to attach to the task. Keystrokes are then forwarded to its PTY, except for the reserved background chord shown in the status bar:

```text
  [attached] npm run dev    Ctrl-\ background
```

Press `Ctrl-\` to return to the dashboard.

### Tag and group

Press `m` to tag the selected task "in use." The task is marked `◆` and placed in the first section:

```text
  fleetcom   ✻ 2      by state · dir · custom

  In use
◆ ✻ cargo watch -x test       test result: ok. 42 passed        1m

  Running
  ✻ npm run dev               VITE v5.0  ready in 312 ms        1m
```

Press `s` to cycle through state, directory, and custom grouping. The active mode is bold in the header. In custom mode, press `g` to assign the selected task to a named group. Named sections are sorted without regard to case, so `API` and `api` are adjacent. They remain separate because group identity is case-sensitive. Unassigned is listed last when at least one task has no group:

```text
  fleetcom   ✻ 2      by state · dir · custom

  api
◆ ✻ cargo watch -x test       test result: ok. 42 passed        2m

  Unassigned
  ✻ npm run dev               VITE v5.0  ready in 312 ms        2m
```

In custom mode, a new command is assigned the selected task's group, which is shown in the spawn prompt (`❯ api ▸ cargo run`). Group assignments are stored with task state and preserved across detach and rerun. See the [command reference](commands.md#the-g-group-picker) for picker mechanics.

### Rename

Press `R` to rename the selected task, starting with its current name. Press `Enter` to save or `Esc` to cancel. Leave the field empty to display the command again. A task's name is displayed in dashboard rows and peek titles:

```text
  fleetcom   ✻ 2      by state · dir · custom

  api
◆ ✻ api tests                 test result: ok. 42 passed        3m

  Unassigned
  ✻ npm run dev               VITE v5.0  ready in 312 ms        3m
```

Both the name and the command are displayed in the attached status bar: `[attached] api tests · cargo watch -x test`. Names are stored in daemon state, preserved across detach and rerun, and included in saved [sessions](sessions.md).

### Save, disconnect, and quit

Press `w`, type a name, and press `Enter` to save the fleet as a [session](sessions.md). Press `q` to disconnect. The daemon and both tasks continue running; run `fleetcom` again to view the daemon's current task state. Press `Q` or run `fleetcom --kill` to stop the tasks (`TERM`, then `KILL` after a two-second grace period) and exit the daemon.

## Security

`fleetcom` runs entirely as your user and never raises or drops privileges. Access is controlled by filesystem permissions: the socket is mode `0600` inside a mode-`0700` directory, and the daemon performs no peer authentication. Any process running as your user can therefore connect, spawn commands, and read task output. That is the trust boundary.

### On-disk state

| Path | Mode | Contents |
| -- | -- | -- |
| [runtime directory](#runtime-directory-socket--lock--log) | `0700` | the socket, lock, daemon log, and any capture roots resolved beneath it |
| `<runtime>/default.sock` | `0600` | the client↔daemon socket |
| `<runtime>/daemon.lock` | `0666 & ~umask` when new; otherwise unchanged | the owning daemon's PID, trustworthy only while its `flock` is held |
| `<runtime>/daemon.log` | `0666 & ~umask` when new; otherwise unchanged | stderr from the autostarted daemon |
| [session directory](#config-directory-sessions) | `0700` | saved recipes |
| `<sessions>/<name>.json` | `0600` | directories, commands, managed agents and their session IDs, groups, display names, tags, the flagship, stopped flags |
| `<sessions>/recovery/` | `0700` | [automatic snapshots](sessions.md#recovery) |
| `<sessions>/recovery/<snapshot>.json` | `0600` | one automatic session recipe |
| `<capture-root>/<pid>-<nonce>/` | `0700` | [Agent hooks, notifiers, extension modules, title commands, and per-run capture files](agent-resume.md#capture-state-and-isolation) |

Saves are atomic: a mode-`0600` temporary file is written in the destination directory, synced, then renamed over the target. No partial or world-readable recipe is exposed. New session and recovery directories are created with mode `0700`. On each save, group and other permissions are removed from the destination directory.

### The runtime directory must be trustworthy

The runtime directory is validated before its contents are used. The path must be a real directory owned by the current user: symlinks and directories owned by another user are rejected. Group or other write access is fatal, because another user could already have planted entries. Any remaining group or other permissions are removed in place.

### What is not protected

Full command lines are persisted in recipes, including any embedded secrets. A token passed as an argument is written to its session file and to every recovery snapshot that captures the task.

The client environment is not persisted. Each client's environment and working directory are sent during the connection handshake and retained in daemon memory. Only the following are preserved in session and recovery files: directories, commands or managed agents with their session IDs, group assignments, display names, tags, the flagship, and whether each task had finished.

### Captured IDs

`fleetcom` passes a captured ID to the agent as one argv element and stores it in the session file's `resume` field. It never inserts the ID into a shell command. Before either use, it validates the ID as lowercase hexadecimal in the `8-4-4-4-12` UUID format. It validates capture payloads, Codex rollout headers, live session records, and session files on load. It never reads session IDs from terminal output.

Capture is enabled only for managed agents launched from the Agent page or loaded from managed session entries. Typed commands run unchanged, without a capture channel. See [Agent session resume](agent-resume.md#validation-boundary).

### Copying text through the terminal

When you copy a selection, or when `fleetcom` forwards an attached task's clipboard store, the text is sent to the host terminal as an OSC 52 escape sequence, including through intermediaries such as SSH connections and terminal multiplexers.

## Operational constraints

### Task lifetime after daemon termination

The daemon holds each PTY master. On daemon termination, the terminals are closed, and the kernel sends `SIGHUP` to every task's process group. On a clean shutdown, `fleetcom` sends `SIGTERM` before `SIGKILL`. After a crash or a direct `SIGKILL`, no grace period is available. HUP-immune processes (`nohup`, `trap '' HUP`) can be left running, but the next daemon neither supervises nor displays them. If the daemon panics while serving one client, only that connection is dropped.

### Commands run through the client's non-interactive shell

`fleetcom` invokes `$SHELL -c`, falling back to `/bin/sh` when `SHELL` is unset. Because the shell is non-interactive, functions and aliases from `~/.zshrc` are unavailable.

### Environment and directory

Each client sends its environment and working directory once, during the connection handshake. `fleetcom` uses this launch context for that client's subsequent spawns, reruns, and session loads. See [Security](#security) for persisted state.

### Scrollback depth is fixed per supervisor

Each supervisor resolves the per-task scrollback depth once, at startup:

| Order | Condition | Depth |
| -- | -- | -- |
| 1 | `--scrollback <lines>` was passed | that value, clamped to 100,000 |
| 2 | `FLEETCOM_SCROLLBACK` parses as a whole number | that value, clamped to 100,000 |
| 3 | otherwise | 2,000 |

Set `0` to disable scrollback. An unparseable `FLEETCOM_SCROLLBACK` is treated as 2,000, and daemon startup does not fail. The daemon resolves the depth at startup from its inherited environment; to change the depth, stop the current daemon with `fleetcom --kill` first. With `--foreground`, the depth is resolved in-process for each invocation.

### Client and daemon protocol versions must match

Mismatched versions are rejected during the handshake. Stop an incompatible daemon with `fleetcom --kill`, which also terminates every running task, then start a new client.

### The daemon serves one client at a time

A second `fleetcom` prints a waiting notice and can attach once the active client disconnects (`q`). Press `Ctrl-C` while waiting to abort without affecting the daemon.

### Shutdown is graceful-first

On `X`, `Q`, `--kill`, or a daemon shutdown signal, `fleetcom` sends `SIGTERM` to each task's *process group*, then `SIGKILL` after two seconds.

- Exited leaders remain unreaped through escalation. This reserves their process-group IDs, so background children remain signalable.
- On full shutdown (`Q`/`--kill`), one shared grace period is required even when all listed tasks have finished or exited on `TERM`. With no tasks left to clean up, shutdown is immediate.
- Original escalation timers are retained for tasks already terminating.
- A child created by `cmd &` in a non-interactive shell normally remains in its parent's group.
- A process that calls `setsid` or otherwise leaves the group is outside the sweep and must be terminated separately.

### `--foreground` is ephemeral

With `--foreground`, the core runs in-process, with no daemon. Tasks are terminated when you quit, and you cannot reattach later.

### Signalling the daemon is a clean shutdown

Send `SIGTERM`, `SIGINT`, or `SIGHUP` to the daemon to group-kill every task, remove the socket, and exit. This is the same teardown as `Q` or `fleetcom --kill`.
