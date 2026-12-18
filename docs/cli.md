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
events = ["running", "completed", "failed", "interrupted"]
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
| 2 | actionable user error (unknown project/task, bad config, withdrawal rejected, …) |

## Task states

`queued → running → validating → terminal`, with `withdrawn` and `failed`
as alternate results. The stored row rests at `terminal` after a result is
recorded; `list`/`show` display the effective result (`completed`,
`failed`, `withdrawn`) instead.

## Failure stages

`workspace_creation`, `executor_startup`, `execution`,
`permission_enforcement`, `execution_timeout`, `validation`,
`change_verification`, `commit_creation`. A failure records stage + detail
and never retries; the worker continues with the next queued task.
