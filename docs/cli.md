# CLI reference

Single binary, one command family: `factory <command>`.

## Commands

### `factory init`

Register the Git repository containing the current directory. Writes
`.factory/config.toml` from a template when absent (never overwrites).
Fails with exit 2 outside a Git repository.

### `factory projects`

List registered projects: id, base branch, repository path.

### `factory submit <file> [--project <id>] [--title <text>]`

Queue an implementation task from a Markdown specification file.

- `--project` defaults to the registered repository of the current
  directory; pass it explicitly from elsewhere.
- `--title` defaults to the first Markdown heading, else the file stem.

Prints a JSON receipt:

```json
{"task_id":"TASK-001","project":"career-ops","status":"queued"}
```

### `factory list [--project <id>] [--json]`

Show the inbox. `--json` emits an array with id, project, title, state,
outcome, submitted_at.

### `factory show <task> [--json]`

Full detail: specification, state, timestamps, failure stage/detail, branch
and commit refs, validation results, executor output tail, workspace path.

### `factory remove <task>`

Withdraw a **queued** task. Running tasks are never interrupted; withdrawing
a running or finished task exits 2.

### `factory task pause <task>`

Pause a **queued** or **running** task. A running task's executor process
group is terminated gracefully (SIGTERM, then SIGKILL); its workspace,
branch, commits and uncommitted changes stay in place. The paused state is
durable: the scheduler skips paused tasks across factory or machine
restarts. Any other state exits 2.

### `factory task resume <task>`

Resume a **paused** task: back to `queued` on the same workspace (the
dirty worktree is reused as-is, never reset). Any other state exits 2.

### `factory task retry <task>`

Retry a **failed** task: back to `queued` on the same branch with the
stale attempt results cleared (outcome, failure stage/detail, timestamps,
validation, output tail). Workspace recovery is shared with resume: the
dirty worktree is reused when present, recreated from the branch when
only the branch remains, or initialized normally when the failure
preceded workspace creation. Any other state exits 2.

### `factory task discard <task>`

Discard a task after an interactive `Confirm discard? [y/N]: ` prompt
(only `y`/`yes` confirms; Enter, `n`, Ctrl-C and EOF cancel with exit 0
and no state change). Confirmed discards stop active execution, remove
the task worktree (dirty changes included) and branch, then delete the
task with its events and notifications in one transaction. Discard never
sends Telegram notifications.

All four transitions are appended to the durable local log
`$FACTORY_HOME/logs/lifecycle.log`. Pause, resume and retry enqueue
Telegram success notifications (subject to the configured event list) and
best-effort `*_failed` alerts; discard logs locally only.

### `factory history <task>`

Chronological event log (submitted, claimed, workspace_created,
executor_finished, result_*, delivered, …).

### `factory logs <task> [--follow]`

Display the complete collected executor output for a task, with stdout and
stderr preserved in observed chronological order. `--follow` prints existing
output and streams new output while the task is queued or running, exiting
once the task reaches a result state.

Logs are persisted incrementally in a task-specific file under Factory
control (`logs/tasks/<task>.log`) as execution proceeds, so partial output
survives failures, timeouts and interruptions. Resolved machine-wide secret
values are redacted before anything is written to the log file, the live
stream, or the SQLite `executor_output_tail` preview. `factory show` retains
its 8,000-byte tail preview.

### `factory worker [--poll-seconds <n>]`

Run the background worker in the foreground (default poll 5s). Claims the
oldest queued task, executes it end to end, repeats. Idle polls are a
single DB query. `Ctrl-C` or SIGTERM stops it between tasks; a task killed
mid-run is reconciled to `interrupted` by the next worker start.

### `factory mcp`

Serve the MCP interface over stdio (see agent-integration.md).

### `factory service install|start|stop|restart|status|logs [--lines <n>]`

Manage the launchd LaunchAgent `com.codefactory.worker`.

### `factory secrets set <NAME>`

Prompt for a secret value without echo and create or update it in the OS
native credential store (macOS Keychain, Linux kernel keyring/Secret
Service, Windows Credential Manager). The value is never printed and never
written to configuration files. No environment-variable or file fallback is
used.

### `factory secrets list`

List names allowlisted in `$FACTORY_HOME/config.toml` with their
configuration status and availability (`available`, `missing`,
`unavailable`). Values are never displayed.

### `factory secrets remove <NAME>`

Delete the named entry from the OS native credential store. The machine
allowlist is left unchanged.

### `factory notifications test`

Send a test Telegram message through the machine-wide configuration in
`$FACTORY_HOME/config.toml` without executing a task. Exits 0 and prints the
target chat ID on success; exits nonzero with a token-free diagnostic when
notifications are disabled, credentials are missing, or Telegram rejects
the request.

Telegram settings are machine-wide, opt-in, and disabled by default:

```toml
[notifications.telegram]
enabled = true
chat_id = "123456789"
events = ["running", "completed", "failed", "interrupted", "paused", "resumed", "retried"]
```

Store the bot token with `factory secrets set telegram-bot-token`. The token
is kept in native credential storage, never in TOML, SQLite, or logs, and is
not part of the executor secret injection allowlist. Task transitions insert
pending notifications into a transactional SQLite outbox; the worker's
dispatcher delivers them with bounded retries (5 attempts, exponential
backoff, Telegram rate-limit intervals respected) and resumes pending
deliveries after a restart.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | success |
| 1 | unexpected/internal error |
| 2 | actionable user error (unknown project/task, bad config, withdrawal or lifecycle action rejected, …) |

## Task states

`queued → running → validating → terminal`, with `withdrawn` and `failed`
as alternate results. The stored row rests at `terminal` after a result is
recorded; `list`/`show` display the effective result (`completed`,
`failed`, `withdrawn`) instead.

Owner lifecycle commands add `paused` (skipped by the scheduler until
`factory task resume`) and the transient `discarding` marker used while a
confirmed discard cleans up Git resources and deletes the row.

## Failure stages

`workspace_creation`, `executor_startup`, `execution`,
`permission_enforcement`, `execution_timeout`, `validation`,
`change_verification`, `commit_creation`. A failure records stage + detail
and never retries automatically (`factory task retry` is manual); the
worker continues with the next queued task.
