# Installation

Code Factory runs on macOS. The binary is a single Rust executable that
provides the CLI, the MCP server, and the background worker.

## Prerequisites

On the machine (the app itself needs these):

- macOS with `/usr/bin/sandbox-exec` (present on all supported versions;
  required to enforce executor permissions — restricted execution fails
  with a diagnostic rather than running unsandboxed if unavailable).
- `git` on `PATH` (the factory drives Git through the command-line tool).
- A compatible executor command for the executor role. The default
  `factory init` template uses OMP with Jevstice, but neither is a mandatory
  runtime dependency: point `[executor] command` at any harness that reads
  instructions from stdin, works in the assigned directory, and exits with a
  status. `factory init` itself does not require OMP or Jevstice installed.

For the executor (configured per project, not by the factory):

- Whatever tooling your `[executor] command` and `[validation] commands`
  need. Validation commands default to an empty list (skipped); Factory
  never discovers tests or assumes a programming language. Credentials stay
  in the environment; nothing is stored in plaintext in the config.

## Install the binary

```sh
cd /path/to/code-factory
cargo install --path .
```

Verify:

```sh
factory --help
```

## First run

```sh
cd ~/src/my-repo        # any Git repository
factory init            # registers the repo, writes .factory/config.toml
$EDITOR .factory/config.toml
factory projects        # confirm registration
```

`factory init` never overwrites an existing `.factory/config.toml`.

## Storage layout

All persistent state lives under `~/Library/Application Support/factory/`:

| Path | Purpose |
| --- | --- |
| `factory.db` | SQLite inbox and authoritative structured task logs: projects, tasks, attempts, events, `task_log_events`, notifications |
| `worktrees/<project>/<task>/` | per-task execution workspace, immutable specification, and `session/` storage |
| `logs/worker.log`, `logs/worker.err.log` | launchd worker logs |
| `logs/tasks/<task>.log` | legacy per-task logs (migrated idempotently into SQLite as generic legacy output; original files preserved) |

Set `FACTORY_HOME=/some/dir` to relocate everything (tests, non-standard
installs).

## Machine-wide secrets

Executor credentials live in the OS native credential store, not in the
repository and not in Factory's generated service configuration. The
machine-local allowlist is `$FACTORY_HOME/config.toml`:

```toml
[secrets]
inject = [
    "TYPESAFE_API_KEY",
]
```

Store values with `factory secrets set <NAME>` (secure, no-echo prompt) and
check them with `factory secrets list`. Any environment variable name is
supported; none are injected unless listed in this machine-local file.
Projects cannot grant themselves access to machine credentials.

## Telegram notifications

Optional outbound Telegram notifications are configured machine-wide in
`$FACTORY_HOME/config.toml` and apply to every registered project:

```toml
[notifications.telegram]
enabled = true
chat_id = "123456789"
events = ["running", "completed", "failed", "interrupted"]
```

Disabled by default; missing files or sections leave notifications off with
no outbox rows, dispatcher, credential access, or HTTP traffic. Store the
bot token in native credential storage:

```sh
factory secrets set telegram-bot-token
factory notifications test
```

The token is never written to TOML, SQLite, or logs and is not injected into
executors. Notification delivery runs asynchronously inside the background
worker from the transactional SQLite outbox.

Secrets are read from native storage immediately before each executor
spawn, so rotating one with `factory secrets set` affects the next task
without reinstalling or restarting the service. The worker's own
environment is not modified. If a configured secret is missing or the
native store is unavailable, the task fails at `executor_startup` with a
diagnostic naming the secret; there is no environment or plaintext
fallback.

## Install the background service

```sh
factory service install   # writes ~/Library/LaunchAgents/com.codefactory.worker.plist and loads it
factory service status    # launchctl print output
factory service logs      # tail worker logs
```

The LaunchAgent starts at login and keeps the worker running; if the worker
exits with an error, launchd restarts it. To run in the foreground instead
(useful while learning), skip the service and run:

```sh
factory worker --poll-seconds 5
```

Only one worker should claim tasks at a time; the claim itself is atomic in
SQLite, so accidental overlap still cannot double-run a task.
