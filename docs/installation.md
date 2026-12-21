# Installation

Code Factory (HCF) runs natively on **macOS** and **Linux**. The binary is a
single Rust executable that provides the CLI, the MCP server, and the
background worker. Both platforms use the same commands, project
configuration and permission semantics.

## Choose your platform

| Platform | Guide | Background manager | Sandbox | Credentials |
| --- | --- | --- | --- | --- |
| macOS | [macOS installation guide](installation-macos.md) | launchd LaunchAgent (`com.codefactory.worker`) | Seatbelt (`/usr/bin/sandbox-exec`) | macOS Keychain |
| Linux | [Linux installation guide](installation-linux.md) | systemd user service (`factory-worker.service`) | Bubblewrap + seccomp (mandatory) | Kernel Keyring + Secret Service |

Follow the platform guide from a fresh machine through a working background
worker. Each guide includes dependency installation, verification,
building, project setup, storage, credentials, service management and
troubleshooting.

## Prerequisites at a glance

On the machine (the app itself needs these):

- **macOS:** `/usr/bin/sandbox-exec` (present on supported macOS versions;
  required to enforce executor permissions), `git`, and Rust/Cargo to build.
  The [macOS guide](installation-macos.md) covers Xcode command-line tools,
  toolchain and sandbox verification.
- **Linux:** `git`, Bubblewrap (`bwrap`), a kernel with seccomp filters and
  unprivileged user namespaces, the systemd user manager (`systemctl --user`)
  for background operation, and the Secret Service + kernel keyring for
  credentials. The [Linux guide](installation-linux.md) provides verified
  Ubuntu and Fedora build-time and runtime dependency commands.
- Both platforms require a compatible executor command. The default
  `factory init` template uses OMP with Jevstice, but neither is a mandatory
  runtime dependency: point `[executor] command` at any harness that reads
  instructions from stdin, works in the assigned directory, and exits with a
  status. `factory init` itself does not require OMP or Jevstice installed.

For the executor (configured per project, not by the factory):

- Whatever tooling your `[executor] command` and `[validation] commands`
  need. Validation commands default to an empty list (skipped); Factory
  never discovers tests or assumes a programming language. Machine
  credentials are stored in the OS credential store and injected only when
  allowlisted; nothing secret is stored in plaintext configuration.

## Install the binary

```sh
cd /path/to/code-factory
cargo install --path .
```

Verify:

```sh
command -v factory
factory --help
```

## First run

```sh
cd ~/src/my-repo        # any Git repository
factory init            # registers the repo, writes .factory/config.toml
$EDITOR .factory/config.toml
factory projects        # confirm registration
```

`factory init` never overwrites an existing `.factory/config.toml`. See
[project setup](project-setup.md) for executor, validation and permission
configuration. Platform-specific first-run and verification details are in
the [macOS guide](installation-macos.md) and [Linux guide](installation-linux.md).

## Storage layout

All persistent state lives under a single root:

- **macOS:** `~/Library/Application Support/factory/`
- **Linux:** `$XDG_DATA_HOME/factory/` when `XDG_DATA_HOME` is nonempty,
  otherwise `~/.local/share/factory/`
- **Both platforms:** a nonempty `FACTORY_HOME` overrides the platform
  default. The CLI and background worker resolve the same root.

| Path | Purpose |
| --- | --- |
| `factory.db` | SQLite inbox and authoritative structured task logs: projects, tasks, attempts, events, `task_log_events`, notifications |
| `config.toml` | Machine-local configuration: secret allowlist, Telegram notifications, worker concurrency |
| `worktrees/<project>/<task>/` | per-task execution workspace, immutable specification, and `session/` storage |
| `logs/lifecycle.log` | Append-only owner lifecycle transition log (pause/resume/retry/discard) |
| `logs/tasks/<task>.log` | Legacy per-task logs (migrated idempotently into SQLite as generic legacy output; original files preserved) |
| `logs/worker.log`, `logs/worker.err.log` | macOS launchd worker logs (Linux worker output goes to journald) |

Set `FACTORY_HOME=/some/dir` to relocate everything (tests, non-standard
installs). The macOS and Linux guides describe storage verification and
worker access in detail.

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

- **macOS:** entries live in the login Keychain; see the
  [macOS credential section](installation-macos.md#machine-wide-secrets-and-keychain).
- **Linux:** entries use the kernel keyring persistent cache backed by
  Secret Service; see the
  [Linux credential section](installation-linux.md#machine-wide-secrets-and-credentials)
  for headless and systemd worker details.

Secrets are read from native storage immediately before each executor
spawn, so rotating one with `factory secrets set` affects the next task
without reinstalling or restarting the service. The worker's own
environment is not modified. If a configured secret is missing or the
native store is unavailable, the task fails at `executor_startup` with a
diagnostic naming the secret; there is no environment or plaintext
fallback. Secret values are never written to TOML, SQLite, generated
service units, or logs.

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

## Background service

Both platforms manage the worker through the same CLI commands, using the
native service manager exclusively:

```sh
factory service install   # writes and loads/starts the platform service
factory service status    # platform service status
factory service logs      # recent worker logs (journald on Linux)
```

- **macOS:** installs `~/Library/LaunchAgents/com.codefactory.worker.plist`
  and loads it with `launchctl`. See the
  [macOS service instructions](installation-macos.md#install-the-background-service).
- **Linux:** installs `~/.config/systemd/user/factory-worker.service` and
  enables/starts it with `systemctl --user`. See the
  [Linux service instructions](installation-linux.md#install-the-background-service).

The service starts at login and restarts the worker on unexpected failure.
To run in the foreground instead (useful while learning, or on Linux when
no systemd user manager is available), skip the service and run:

```sh
factory worker --poll-seconds 5
```

Only one worker should claim tasks at a time; the claim itself is atomic in
SQLite, so accidental overlap still cannot double-run a task. Within one
worker, tasks run concurrently up to `[worker] max_concurrent_tasks`:

```toml
[worker]
max_concurrent_tasks = 2
```

Default 1 (strictly sequential); positive integers only; the value is read
once at worker startup, so changes apply on the next restart and an invalid
value fails startup (exit 2) without affecting runtime operations like
secret resolution or notifications. One slot is held for the whole pipeline
(workspace, executor, validation, repairs, finalization) and the limit is
shared across all projects.
Platform guides cover service logs, foreground behavior, optional lingering
on Linux and troubleshooting.

## Documentation map

- [macOS installation guide](installation-macos.md)
- [Linux installation guide](installation-linux.md)
- [Project setup](project-setup.md)
- [CLI reference](cli.md)
- [Updating](updating.md)
- [Troubleshooting](troubleshooting.md)
