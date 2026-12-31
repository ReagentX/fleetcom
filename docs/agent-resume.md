# Agent session resume

To reopen an agent conversation from a saved recipe, you need its session ID. No process state is stored in session files, and without an ID, a relaunched agent ordinarily starts fresh. Launch a managed task from the spawn prompt's Agent page to enable ID capture. The validated ID is then used for named saves, recovery snapshots, and reruns (`r`).

## Two kinds of task

The task kind is determined by how you start it, not by the command text:

- **Literal.** Type a command on the Command page, or load a literal session entry, to run its text unchanged under `$SHELL -c`. Even a bare `claude` is run without instrumentation, capture, registry reads, or automatic resume. The same text is used on rerun and save. Screen previews are still available through the display-only summary adapter selected by the command's first word.
- **Managed.** Pick an agent on the Agent page (`n`, then `Tab`), or load a managed session entry. `fleetcom` resolves the binary on the connected client's `PATH` and executes it directly, without a shell. It configures the launch argv and capture, and it uses the captured ID to reopen the conversation on rerun and reload. The program word is displayed in the task row.

There are no settings for managed launches. To supply flags, type a literal command and run it without management.

## Workflow

1. Press `n`, or use `@` to pick a directory first. Press `Tab` for the Agent page. Select an agent on your launch `PATH` (`claude`, `codex`, `grok`, `omp`, or `agy`) and press `Enter` to launch it.
2. Press `Enter` to attach and `Ctrl-\` to return to the dashboard. Depending on the agent, we pin an ID at launch, capture one during the session, or do both. For capture, we use a hook, notifier, extension, title command, or matching live registry record.
3. Press `w`, enter a session name, and press `Enter` to save the agent name and current session ID in a [managed entry](sessions.md#format).
4. Run `fleetcom <session>` or press `o` in the dashboard to launch new processes from the recipe and resume managed conversations by ID.

Press `r` on a finished managed task to rerun it with the same task ID, tag, group, and name. To resume the conversation, we check the capture file first, then the registry, then the launch ID. We can still use a matching registry record after exit if we find one.

Without a conversation ID, you start fresh on rerun or reload. For example, you won't have an ID if you save a new `omp` task before the first turn or a new `agy` task before the first prompt. In `codex`, we may have no ID if we cannot chain the configured notifier.

In `claude`, you can save [an ID without a transcript](#missing-transcripts) before sending your first prompt.

## Process identity

For managed launches, we execute the agent directly so we can check Claude captures, Claude registry records, and agy captures against the task leader's PID. With `$SHELL -c` and a login shell such as csh or tcsh, we'd get the shell's PID instead.

With a shebang script, we keep the same PID because we run the interpreter in the same process. If you use a wrapper to start the agent as a child process, we get the wrapper's PID instead.

Managed agents are launched with the connected client's environment, sent at connect and reconnect. That environment was captured after sourcing the client's shell startup files. To apply a dotfile edit, start a client from a new shell. On rerun, the current launch context is used.

This was verified on 2026-10-05 with marker exports in a scratch `ZDOTDIR`:

- In Claude Code 2.1.289 tool commands, the launch environment and `.zshenv` exports were available.
- In codex-cli 0.160.1, each command was run as `/bin/zsh -lc`.

In those probes, no environment additions from an intermediate shell were lost.

## Capture state and isolation

We install hooks, notifiers, extension modules, and title commands once per runtime root. Since you can launch an agent in a different directory, we pass absolute paths to these assets. We resolve a relative `FLEETCOM_RUNTIME_DIR` against the daemon's working directory. If you leave `FLEETCOM_RUNTIME_DIR` unset, we use the platform runtime or cache directory, partitioned by session directory.

For each supervisor installation, `fleetcom` creates a private mode-`0700` `<root>/<pid>-<nonce>` namespace with:

- `claude-settings.json`, mode `0600`
- `codex-notify.sh`, mode `0700`
- `omp-capture.js`, mode `0600`: imported as a module, so no executable bit is required
- `agy-settings.json`, mode `0600`
- `task-<id>-<run>.json` capture paths

Isolation rules:

- `fleetcom` uses a random nonce to separate concurrent supervisors and to avoid reusing a namespace after PID reuse.
- `fleetcom` uses a distinct run number on each rerun, so a displaced process cannot overwrite the replacement's capture file.
- During installation, `fleetcom` makes a best-effort removal of namespaces whose owner process no longer exists, and leaves other root entries unchanged.
- If the assets cannot be installed, `fleetcom` refuses the managed launch: without the overlay, a `codex` conversation would run in the shared server.

## Evidence sources

The `fleetcom` daemon supervises each managed agent process. A conversation handed off to the agent CLI's own background service is outside that task. The design rule follows: keep the conversation in the task's process, and accept captured IDs only from that process.

All validation on 2026-10-04 was performed on macOS; Linux was not tested.

### `claude`

#### Launch

You can specify a Claude ID at launch. For a fresh managed launch, `fleetcom` generates a v4 UUID and passes it before the settings overlay:

```text
--session-id <uuid> --settings <namespace>/claude-settings.json
```

To resume, `fleetcom` passes `--resume <uuid>` followed by `--settings`. Two keys are layered over your settings for the launched process alone; your settings files are not modified.

#### Missing transcripts

We assign an ID when you launch a new Claude session, but you won't have a transcript until you send your first prompt. If you run `claude --resume <uuid>` without a transcript for that ID, you'll get "No conversation found" and exit status 1.

When you press `r`, we discard the saved ID and start fresh in two cases.

- **Missing transcript.** We received a `SessionStart` payload for the ID but saw no conversation during the last run. On rerun, we found no file at the absolute path in `transcript_path`. If we can't check that path, we keep the ID.
- **Failed resume.** We received no `SessionStart` payload during the last run. We got exit status 1 and saw `No conversation found with session ID: <uuid>` on the final screen. We start fresh only if you rerun with the same Claude home directory and the same `claude` binary.

In either case, we assign a new ID and show the old one on the status line as `started fresh, no conversation <uuid>`. You can also get "No conversation found" in the wrong project, so you may still be able to resume with the old ID in the original project.

Otherwise, we try the saved ID and keep it even after a failed resume. For example, when you load a session or restore a recovery snapshot, we have no previous run to check. If you quit before sending a prompt, you'll see a failed task with "No conversation found". Press `r` with the same home and binary to start fresh.

#### Agent view is disabled

The first key, `"disableAgentView": true`, disables agent view: `claude agents`, `--bg`, `/background`, and Claude's on-demand daemon. With agent view enabled, a conversation can be handed off to that daemon, outside the task's process. In a managed task, you therefore cannot background a conversation:

- `/background` is unavailable.
- You cannot park the conversation by pressing Left arrow on an empty prompt.
- With `/fork`, you start a sub-agent inside the task's process instead of a background session.

#### `SessionStart` hook

A `SessionStart` hook is registered through the second key:

```text
{ printf '%s\n' "$PPID"; cat; } > "$FLEETCOM_CAPTURE_FILE"
```

The first line of the capture file is the parent Claude process's PID; the rest is the hook's JSON payload. `fleetcom` reads `session_id` from that payload only when the PID is the task leader's. It rejects captures written by any other process.

#### Session registry

Claude session records are also available at `<claude-home>/sessions/<pid>.json`, one per session. `fleetcom` reads the direct path for the task leader's PID.

It accepts a record only with `kind` set to `interactive` and with `pid`, `cwd`, and `startedAt` corresponding to the task:

- `pid` matches the filename's PID.
- `cwd` is identical to the task's working directory or resolves to the same path.
- The process start is within 30 seconds of the task spawn.

Missing, malformed, and mismatched records are ignored. From an accepted record, only the session ID is read; `status` and `waitingFor` are ignored. For blocked status, `fleetcom` uses Claude's OSC 7501 reports for managed and literal tasks alike (see the [preview cascade](commands.md#peek)).

#### PID ownership

`fleetcom` validates hook captures and looks up registry records using the task leader's PID. With direct execution in a managed launch, this is the Claude process. Other PID stamps are rejected, and the next source is tried. A conversation selected after launch, including through `/clear`, can therefore still be followed through its registry record.

#### Live validation: 2026-10-04, Claude Code 2.1.289

With agent view enabled:

- After `/fork`, `/background`, or Left arrow on an empty prompt, a process other than the task wrote the capture file.
- A rerun with such an ID exited with status 1 and "… is running in the background. Run `claude attach <id>` …".
- After Left arrow, the original ID was still in the registry. A rerun with that ID reopened a snapshot without the later turns.

With `disableAgentView` in the overlay:

- No handoffs were observed.
- The sub-agent started through `/fork <directive>` ran in-process, and the same ID was present in the capture file, registry, and spawn-time metadata.
- The task's PID was stamped in the capture at startup and again after `/clear`.

#### Live validation: 2026-12-05, Claude Code 2.1.337

We launched and resumed sessions with the fresh-launch argv (`--session-id <uuid> --settings …`) and resume argv (`--resume <uuid> --settings …`) unchanged.

- We observed `SessionStart` hook invocations at startup (`"source": "startup"`), after `/clear` with a new ID and the same PID stamp, and on resume (`"source": "resume"`).
- We found the Claude process's PID on the first line of each capture and the validated keys in the registry record, with the new ID recorded after `/clear`.
- During a Bash permission dialog, we found `waiting` with `"waitingFor": "permission prompt"` in the registry.

With `disableAgentView` in the overlay:

- We observed no new process or registry change after pressing Left arrow on an empty prompt.
- We received `Unknown command` for `/background`.
- We ran the sub-agent through `/fork <directive>` in-process, with the capture and registry IDs unchanged.
- We exited with status 0 through `/exit`.

For an unknown ID, we received "No conversation found with session ID: …" with exit status 1. We did not re-run the handoff cases with agent view enabled.

#### Live validation: 2026-12-27, Claude Code 2.1.358

- We ended sessions before sending a prompt, once with `SIGTERM` and once with `/exit`. In both cases, we found no transcript. When we tried to resume, we got "No conversation found" and exit status 1.
- After `/clear`, we found a transcript under the new ID and resumed the conversation without sending another prompt.
- We received the transcript path in the `SessionStart` payload before the first write to that path. When we set `CLAUDE_CONFIG_DIR` in a wrapper script, we received a path under that directory.
- On a failed resume with an unknown ID, we received no `SessionStart` payload. At 50 columns, we saw a line break just before the ID.

### `codex`

#### Launch

You cannot choose a Codex ID at launch. `fleetcom` adds these arguments for managed launches, after `resume <uuid>` when resuming:

```text
--no-daemon -c 'notify=["<namespace>/codex-notify.sh"]'
```

When capture is unavailable, `fleetcom` omits the notify override; see [When capture is skipped](#when-capture-is-skipped).

#### Embedded mode

Since Codex 0.157.0, plain `codex` connects to a shared background server. `fleetcom` passes `--no-daemon` to use embedded mode, even with a shared server already running: Codex then neither connects to that server nor starts one, and it displays no startup warning.

`fleetcom` does not substitute `-c features.daemon_auto_start=false`. In 0.174.0, every `features.<name>` boolean is allowed in shared-server mode. With that override, you encounter a blocking "incompatible feature settings" modal after a comparison of feature settings with the running server. If you accept the recommended option, you restart that server and persist the setting. Support for the key was also removed and restored within 0.168.

In embedded mode, the conversation stays in the task's process, outside the shared server: you cannot find the task in `codex agents` or reach it through `codex queue`. `fleetcom` includes `--no-daemon` on every managed launch, even without capture. Otherwise, killing the task would terminate only the TUI client and leave the conversation running in the shared server.

#### Notification validation

After each turn, Codex invokes the notify script with `agent-turn-complete` JSON as its argument. One Codex process emits notifications for several threads: the conversation on screen, each spawned sub-agent, and a hidden title thread. Only the first is the task's conversation, so `fleetcom` does not use the notified `thread-id` directly. It validates each notification at arrival, because title notifications have been observed both before and after root notifications, and writing a later title payload verbatim would overwrite the accepted root.

The script validates through `"$FLEETCOM_BINARY" --codex-notify-v1 "$1"`, an internal mode of the daemon's binary:

1. Accept only an `agent-turn-complete` payload with a strict UUID `thread-id`.
2. Check `CODEX_HOME`, then `$HOME/.codex`, in the launch environment. Treat empty values for `CODEX_HOME` and `HOME` as unset.
3. Find the notified thread's rollout under `<codex-home>/sessions/<YYYY>/<MM>/<DD>/`, and read its first line.
4. Use the thread's own ID for a root, or the root ID recorded in a sub-agent's header.

The rollout and header are already on disk at notification time. A thread is accepted only when exactly one rollout is named for it and the header matches one of those formats. No rollout is saved for the title thread, so the title thread is always rejected.

`fleetcom` looks up only the thread ID from the task's own notification: it lists the dated directories to find the rollout, then reads only the first line. It does not infer ownership from other sessions in the store.

On acceptance, the bare root UUID is written, without a newline, to `<capture>.<pid>.tmp` beside the capture file, then renamed over `FLEETCOM_CAPTURE_FILE`, so a partial file is never read. On refusal, the slot is preserved and nothing is written. Nothing is printed in this mode, and the calling script ignores its informational exit status. In-TUI session changes are captured after a completed turn in the resumed conversation.

#### Capture format

The v1 capture format is fixed: exactly one bare UUID. On read, the entire contents must be a valid UUID, without trimming. `fleetcom` does not reparse the notification or read the rollout at that point: the root remains accepted after rollout compression, and no conversation text is written to the capture file. An older script's JSON payload is rejected, and `fleetcom` falls back to the launch ID, or to no ID if none is known.

#### Validator binary

`fleetcom` sets `FLEETCOM_BINARY` to the daemon's executable and, at each `codex` spawn, probes it for an existing regular file with an execute bit. A binary replaced under a running daemon behaves differently by platform:

- **Linux:** the path read through `/proc/self/exe` ends in ` (deleted)`. `fleetcom` rejects that nonexistent path.
- **macOS:** the same path refers to the newly installed binary. If the binary is replaced with an older release, the notify flag is unrecognized and no capture is written.

In either case, the chained notifier continues to run.

#### Chaining a configured notifier

To preserve a configured notifier, `fleetcom` reads bare top-level keys in `$CODEX_HOME/config.toml`, up to the first table header. For a one-line `notify` array of non-empty basic strings, the notifier is invoked after validation:

- Its argv is stored in `FLEETCOM_NOTIFY_CHAIN`, joined by newlines.
- The notification payload is appended before invocation.
- The script execs the chain even if the validation binary is missing, refuses the payload, or crashes.

With an absent setting or an empty array, the script runs only validation.

#### When capture is skipped

`fleetcom` injects the notify override and environment only after confirming that it can chain the configured route and that the binary is an existing regular file with an execute bit. It does not inject them in these cases:

- An argument is empty or contains a newline or NUL, which the chain encoding cannot represent.
- An existing `config.toml` cannot be read.
- A line above the first table header is not a bare key assigned a recognized single-line value.
- The binary fails that check.

In each case, `fleetcom` launches with only `--no-daemon`, and no capture. The reason is reported on the status line: `` `notify` config can't be chained `` for the first three cases, or `fleetcom binary replaced; restart the daemon` for the last.

#### Live validation: 2026-09-28, Codex 0.157.1 and 0.158.0

We used the official macOS arm64 executables, isolated homes, and a scripted loopback Responses server.

- In both releases, the capture script of that date, which copied the notification JSON verbatim, wrote the JSON and passed it to the configured notifier.
- After saving and loading through foreground fleetcom, the same thread ID was present and its history was reopened.
- Both releases were tested with `--no-daemon`.
- The ID was also captured and saved in separate default-launch probes, but no managed Codex daemon was installed or running in those fresh homes.
- Real-account behavior was not verified.

The [recorded terminal fixtures](../tests/corpus/codex_0158_terminal/README.md) preserve resumed-history and clipboard output from those runs. Offline replay checks the recorded display and OSC 52 forwarding; it does not run the notifier or execute save/load. The separate `tests/daemon_resume.rs` integration tests exercise session resume with stub agents.

#### Live validation: 2026-10-04, codex-cli 0.160.0

- Over nine TUI sessions, we received three thread IDs from one process: the unsaved title thread, a sub-agent, and the root.
- We received the title thread's notification before the root's in three sessions and after it in six, and we found no rollout for the title thread even minutes later.
- For a root or sub-agent turn, we found the thread's rollout header on disk at least 2.5 s before its notification, with `task_complete` recorded 21–256 ms before the notification.
- When attempting to resume the title thread, we received "No saved session found".
- For the sub-agent, we received "cannot resume an unloaded multi-agent v2 sub-agent through its parent".
- With the notify override alone, we saw `⚠ 1 warning` in the footer. With the notify override and `features.daemon_auto_start=false`, we saw none.
- With an unknown `features.*` key, we completed startup with an unrecognized-setting warning.
- We did not test a Codex version predating `daemon_auto_start`.

#### Live validation: 2026-12-05, codex-cli 0.174.0

- We confirmed acceptance of `--no-daemon` after `resume <uuid>` and the notify override.
- For an unknown ID, we received "No saved session found with ID …" with exit status 1.
- In an isolated home with a shared server already running, we launched with `-c features.daemon_auto_start=false` and no notify override, as without capture, and encountered the blocking "Background server has incompatible feature settings" modal. With `--no-daemon`, we observed neither the modal nor a connection to the server's socket.
- We confirmed the same notification payload (`agent-turn-complete` with `thread-id`), rollout header layout, and `codex resume <uuid>` command.
- We still received and refused title-thread notifications without a rollout, accepted the root, and resolved a sub-agent's notification to its root.

### `grok`

You can specify a Grok ID at launch, but you cannot inject a live-capture channel. `fleetcom` passes `--session-id <uuid>` for a fresh launch or `--resume <uuid>` to resume. No overlay is added.

#### Live validation: 2026-12-05, grok 1.0.104

- We confirmed the pinned `--session-id` as the session's real ID: we found its directory, `~/.grok/sessions/<url-encoded cwd>/<id>/`, before the first prompt.
- With `--resume <id>`, we restored the full conversation, including a pinned session we had never prompted.
- For an unknown ID, we received "No saved copy of session … was found remotely" with exit status 1 after about 0.4 s.
- We ran every session inside the task's process.

### `omp`

For managed launches, `fleetcom` captures the assigned omp ID from the extension's reports rather than pinning one. Since omp 19.4.2, you can use `--session-id <uuid>` to open a session with that ID or start one under it; `fleetcom` omits that flag in managed launches. To use `--resume`, select an existing session.

`fleetcom` loads the extension on every managed launch. To resume, it passes `--resume <uuid>` before the extension argument:

```text
-e <namespace>/omp-capture.js
```

#### Capture extension

The JavaScript module is loaded into the agent process through `-e` and appended to your extensions. On `session_start`, `session_switch`, `session_branch`, and `agent_end`, including after in-TUI `/resume` changes, the module writes `sessionId` as JSON to `FLEETCOM_CAPTURE_FILE`. It reports only IDs usable with `omp --resume`:

- The session is the top-level one: `ctx.agent.kind` is `"main"`. The same handlers are registered for sub-agent sessions, but you cannot resume a sub-agent by ID.
- The session file exists on disk. It is created after the first assistant message.

No dedicated event is emitted for session file creation, so the module reports it at `agent_end`, after every turn. In omp 19.4.5, when you open a session leased by another live process, a continuation is forked at launch and its ID is reported at `session_start`. You can find the old ID under `continuationOf` in the continuation's session header. To open the continuation later, use `--resume` with the old ID.

As a result:

- For a fresh `omp` task, no ID is captured until the end of the first turn. If you save before then, no ID is stored, so you start fresh on reload.
- After switching or branching to a session without a file on disk, the previous ID stays in use until the end of the next turn.

The module writes each report to a temporary file beside the capture file, then renames it over the destination, so a partial payload is never read. Capture is best-effort: the module returns immediately for an empty capture path and ignores write errors.

#### Live validation: 2026-10-04, omp 18.6.1 with a local model

- Nothing was written before the first prompt.
- At the first `agent_end`, the top-level session's ID was written, with its session file present on disk.
- The handlers were also invoked for a sub-agent at `session_start` and `agent_end`, with the sub-agent's own ID. The top-level ID was preserved in the capture.
- After `/fork`, the new ID was reported through `session_switch`.
- After a rewind through `/branch`, the session ID was unchanged and no event was emitted.
- When resuming a session already leased by another live process, a new ID was assigned at the first write and reported at the next `agent_end`.
- No `session_branch` event was observed; its handling was determined from the oh-my-pi source at `v18.6.1`.

#### Live validation: 2026-12-05, omp 19.4.5 with a free model and an isolated agent directory

- We appended the extension through `-e` without replacing your extensions.
- We confirmed the same resume behavior, sub-agent filtering, and `/fork` reporting through `session_switch`.
- We observed a sub-agent's `agent_end` before the top-level session's, with the top-level ID preserved in the capture.
- When opening a session leased by another live process, we received the new ID at `session_start`, rather than at the next `agent_end` as on 18.6.1.
- For an unknown ID, we received `Session "<id>" not found.` with exit status 1 after about 0.08 s.

### `agy`

#### Launch

You cannot pin an ID for a new agy conversation. For a managed launch, we pass the following arguments. To resume a conversation, we prepend `--resume <uuid>`.

```text
--no-server --settings <namespace>/agy-settings.json
```

We override only `title` for this session and leave your settings file untouched. Without a [usable `fleetcom` binary](#unusable-binary), we omit `--settings` and its argument.

#### Shared server

With `sharedServer` or `agentViewOnStart` enabled in your agy settings, you can connect to a shared background server. If you kill the task mid-turn, you can leave work running on that server. To keep the conversation in the task's process, we pass `--no-server` on every managed launch, even without capture.

#### Title command

For each state change, we use the `title` setting to run the following command through `sh -c` with the session state as JSON on stdin.

```text
exec >/dev/null 2>&1; "$FLEETCOM_BINARY" --agy-state-v1 "$PPID"; exit 0
```

- Pass the shell's `$PPID` to identify the agy process.
- Discard stdout and stderr. Otherwise, you'd see any text from stdout in the terminal title.
- Exit 0 even on a rejected state or a missing binary. We routinely reject states without an ID. After 30 consecutive failures in a `statusLine` command, you lose that command for the rest of the session. We assume the same limit for `title`.

#### State validation

In `--agy-state-v1 <pid>`, an internal mode of the daemon's executable, we validate each state before writing anything.

1. Require a capture path in `FLEETCOM_CAPTURE_FILE`.
2. Accept only a positive decimal PID.
3. Accept at most 1 MiB of UTF-8 JSON from stdin. Read one extra byte to detect oversized input.
4. Accept only a strict UUID in `conversation_id`.

After validation, we write the agy PID and conversation ID to `<capture>.<pid>.tmp` beside the capture file. We use the validator's PID in the temporary file name. We then rename the file over `FLEETCOM_CAPTURE_FILE` atomically so we never read a partial write. On rejection, we leave the previous capture untouched.

We print nothing in this mode and ignore the validator's exit status in the title command.

#### Slot format

In v1, write the agy PID in decimal, a newline, and exactly one bare UUID. Omit the trailing newline.

```text
<pid>
<uuid>
```

We discard the rest of the JSON to avoid storing your account email, quota, and working directory. On read, we check the first line against the task leader's PID and validate the remaining bytes as a UUID without trimming whitespace. If we cannot verify both, we fall back to the launch ID or start fresh without one.

#### When an ID is available

- If you save a fresh `agy` task before your first prompt, you save it without an ID and start fresh on reload.
- After `/new`, `/fork`, `/resume`, or a switch in Agent View, you can save the new ID without starting a turn.
- During a switch in Agent View, we may receive an empty ID. We keep the previous ID until we receive another valid one.
- When you [upgrade](commands.md#upgrading-agents) the agent, we resume any conversation for which we captured an ID, even before the first turn.

#### Unusable binary

As with [`codex`](#validator-binary), we check the path to the daemon's executable before each launch. If we find a regular file with an execute bit, we set `FLEETCOM_BINARY` to that path.

Otherwise, we skip capture and leave your `title` command in place. We pass only `--no-server` on a fresh launch and `--resume <uuid> --no-server` on resume. On the status line, you'll see `agy capture unavailable: fleetcom binary replaced; restart the daemon`.

#### Limits

- In Agent View, we capture the ID and report the status of the selected conversation only. You can interrupt work in another conversation by pressing `U` to upgrade.
- During a managed session with capture enabled, you cannot use your own `title` command.
- If you run `/title off`, we stop capturing new IDs and keep the last ID we captured.

#### Live validation: 2026-12-27, agy 1.6.4 on macOS

- We observed the title command on each state change. We found the task leader's PID in the shell's `$PPID`.
- We found no overlay settings in the user's settings file, even after changing another setting during the session.
- We received no ID before the first prompt.
- After `/new`, `/fork`, `/resume`, and a switch in Agent View, we received the new ID without a turn. During an Agent View switch, we received an empty ID first.
- With `--resume <id>`, we reopened a conversation under its original ID. We also resumed one we had never prompted and one we had terminated with `SIGTERM` mid-turn, both under their original IDs.
- With an unknown ID, we received a "not found" warning and landed in an empty session without exiting.
- With an ID already open in another process, we received an "already open" warning and reopened the conversation under the same ID.
- We saw `working` for the duration of a background shell command and for the duration of a sub-agent's work.
- In Agent View, we saw `idle` for the selected conversation even with a turn in progress in another conversation.
- We successfully passed `--no-server` after `--resume <id>`.
- Through `fleetcom`, we saved a managed task, upgraded it with `U`, and reran it after `X`, each time under the same ID.
- We did not test `/title off`.

## ID precedence

Different conversation IDs may be available from different channels during one managed task. The first available ID is selected in this order:

1. The current capture-file payload, if accepted by the harness.
2. The live session registry, implemented by `claude`.
3. The ID pinned or targeted at spawn.

If a capture is rejected, the next source is tried. `fleetcom` uses the same precedence for named saves, recovery snapshots, and reruns. A registry ID is preferred over the spawn pin because it may have been selected after launch, including through `/clear`. A capture-file ID is preferred over the registry ID.

`fleetcom` does not infer conversation ownership from session stores: the owning task cannot be determined from a nearby transcript or rollout. It never reads session IDs from terminal output, because another conversation's valid UUID may appear in examples, quoted commands, or tool output. It does not recover an ID from an exit hint. Without a capture, registry, or launch ID, no ID is saved, and the agent starts fresh on the next launch.

A managed task is saved as `{ "agent": "<word>", "resume": "<uuid>" }`. On rerun and reload, the selector and ID come first in argv:

```text
claude --resume <uuid>
codex resume <uuid>
grok --resume <uuid>
omp --resume <uuid>
agy --resume <uuid>
```

The ID is passed as one argv element, without shell parsing. Before spawning a replacement on rerun, `fleetcom` increments the run number to isolate its capture from the displaced run.

## Validation boundary

`fleetcom` passes a captured ID as one agent argv element and stores it in the session file's `resume` field. Before either use, it validates the ID as lowercase hexadecimal in the `8-4-4-4-12` UUID format. It validates capture payloads, Codex rollout headers, registry records, and session files on load. Malformed values from capture channels are ignored, and session files with malformed IDs are refused. UUID validity alone does not establish conversation ownership.

## Extending capture

Implement `Harness` in [`src/harness/mod.rs`](../src/harness/mod.rs) for each tool. Register it in that file's `AGENTS` table for use in the Agent page, session loading, and summary selection. Include a `SummaryAdapter` for the dashboard preview with each entry; see [`src/harness/summary.rs`](../src/harness/summary.rs). Separate launch construction from evidence collection through these methods:

- `shape`: supply the program word and resume selector. Use the word to identify the tool on the Agent page and in session files. In `harness::intent_args`, place the selector and ID first in resume argv.
- `session_flag`: specify the flag for pinning a session ID on a fresh launch, or return `None` (the default) for tool-assigned IDs. In `harness::plan`, build the conversation-selection argv from this flag and the resume selector.
- `overlay`: return the argv elements to append after conversation selection, the environment entries, and any launch notice. Pass the elements directly to the binary, and report the notice through the supervisor after a successful spawn.
- `parse_capture`: read an ID from the capture file's contents. The task leader's PID is supplied; when other processes can reach the capture channel, use it to refuse a payload that the task's own process did not write.
- `live_session_id`: read the ID published on disk for a live session. Return `None` by default when no registry is available.
- `transcript_missing`: validate the capture against the task leader's PID. Return `true` only if you can confirm a missing transcript at the reported path. We discard the ID on rerun only if we also saw no conversation in that run. Return `false` by default.
- `refused_resume`: check the exit code and final screen for a refusal to resume the requested ID. We skip this check if we read any capture data, even an invalid payload, or if we cannot verify the same home and binary on rerun. Return `true` to discard the ID and start fresh. Return `false` by default.
- `resolve_home`: locate the configuration directory for instrumentation, capture parsing, or registry lookups. Return `None` by default.

Pass the launch environment to `resolve_home`. For Claude and Codex, check the tool's override first, then its dot directory under `$HOME`. Skip empty values for both the override and `HOME`. Store the resolved path with the task so you can look up Claude registry records and Codex rollouts under the launch-time home after a reconnect.

Without an override or `$HOME`, use the supervisor's platform home for those lookups and for Codex configuration.

For Grok, omp, and agy, skip home resolution and pass the environment through unchanged.

## Environment variables

| Variable | Meaning |
| -- | -- |
| `FLEETCOM_RUNTIME_DIR` | Explicit capture-asset root as well as the daemon runtime override. |
| `FLEETCOM_CAPTURE_FILE` | Per-run capture file used by the injected hook, notifier, extension module, or title command. |
| `FLEETCOM_NOTIFY_CHAIN` | Newline-joined argv for the configured Codex notifier; empty when none is active. |
| `FLEETCOM_BINARY` | Path to the daemon executable for validation through `--codex-notify-v1` in the notifier or `--agy-state-v1` in the title command. Omit this override without a usable executable. |
| `CLAUDE_CONFIG_DIR` | Claude home directory (`$HOME/.claude` by default) for registry records (`sessions/<pid>.json`). After a [failed resume](#missing-transcripts), we compare the home directory and binary with those of the previous run. |
| `CODEX_HOME` | Codex home holding `config.toml` for notify routing and the `sessions/` rollouts; defaults to `$HOME/.codex`. |
