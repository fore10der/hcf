# Installation

Code Factory runs on macOS. The binary is a single Rust executable that
provides the CLI, the MCP server, and the background worker.

## Prerequisites

On the machine (the app itself needs these):

- macOS with `/usr/bin/sandbox-exec` (present on all supported versions;
  used to enforce executor permissions).
- `git` on `PATH` (the factory drives Git through the command-line tool).
- A coding-agent CLI for the executor role (for example `claude`), unless
  you point `[executor] command` at something else.

For the executor (configured per project, not by the factory):

- Whatever tooling your `[executor] command` and `[validation] commands`
  need (Node, npm, etc.). Credentials stay in the environment; nothing is
  stored in plaintext in the config.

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
| `factory.db` | SQLite inbox: projects, tasks, events |
| `worktrees/<project>/<task>/` | per-task execution workspace |
| `logs/worker.log`, `logs/worker.err.log` | launchd worker logs |

Set `FACTORY_HOME=/some/dir` to relocate everything (tests, non-standard
installs).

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
