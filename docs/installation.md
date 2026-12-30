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

All persistent state lives under a single root on both macOS and Linux:

- **Default:** `~/.factory/`
- **Override:** a nonempty `FACTORY_HOME` is used directly instead of the
  default. An unset or empty `FACTORY_HOME` selects `~/.factory/`.
- `XDG_DATA_HOME` does not affect Factory storage resolution.

| Path | Purpose |
| --- | --- |
| `factory.db` | SQLite inbox and authoritative structured task logs: projects, tasks, attempts, events, `task_log_events`, notifications |
| `config.toml` | Machine-local configuration: global executors and defaults, global permissions, secret allowlist, Telegram notifications, worker concurrency |
| `worktrees/<project>/<task>/` | per-task execution workspace, immutable specification, and `session/` storage |
| `locks/tasks/<task>.lock` | Stable task ownership and workspace mutation lock files |
| `logs/lifecycle.log` | Append-only owner lifecycle transition log (pause/resume/retry/discard) |
| `logs/tasks/<task>.log` | Legacy per-task logs (migrated idempotently into SQLite as generic legacy output; original files preserved) |
| `logs/tasks/<task>.pid`, `logs/tasks/<task>.pid.meta` | Executor process group PID file and sidecar identity metadata while a task runs |
| `logs/worker.log`, `logs/worker.err.log` | macOS launchd worker logs (Linux worker output goes to journald) |

Set `FACTORY_HOME=/some/dir` to relocate everything (tests, non-standard
installs). Global configuration is `$FACTORY_HOME/config.toml` or
`~/.factory/config.toml`; repository-local configuration remains
`<repository>/.factory/config.toml`. Platform-specific service definition
locations are unchanged: the macOS LaunchAgent stays under
`~/Library/LaunchAgents/`, and the Linux systemd user unit stays under
`$XDG_CONFIG_HOME/systemd/user/` or `~/.config/systemd/user/`.

An installed service definition records the `FACTORY_HOME` resolved when it
was installed and keeps using that value until `factory service install` is
run again. Ordinary startup and binary upgrades do not rewrite an existing
plist or unit. The macOS and Linux guides describe storage verification and
worker access in detail.

## Migrating existing installations

HCF does not migrate storage automatically. Existing installations must
move their data manually. The application never discovers or selects legacy
storage locations, never copies, merges, moves or deletes legacy data, does
not fall back to legacy storage when `~/.factory/` is absent, does not rewrite
existing service definitions during ordinary startup, and does not rewrite
persisted workspace paths or Git worktree metadata. Repository-local
`<repository>/.factory/config.toml` files stay in their repositories and need
no migration.

Existing service installations retain their previously recorded
`FACTORY_HOME` until reinstalled. After upgrading, a CLI run without
`FACTORY_HOME` uses `~/.factory/` while an old service may still use its
legacy recorded root until you run `factory service install` with the
intended environment.

### 1. Identify the previous home directory

- If `FACTORY_HOME` was set in your environment or service definition, that
  value was the previous home.
- Check the installed service definition, which records the root used by the
  worker:
  - **macOS:** `grep -A1 FACTORY_HOME ~/Library/LaunchAgents/com.codefactory.worker.plist`
  - **Linux:** `grep FACTORY_HOME ~/.config/systemd/user/factory-worker.service`
    (or `$XDG_CONFIG_HOME/systemd/user/factory-worker.service`)
- Without an override, the legacy platform defaults were:
  - **macOS:** `~/Library/Application Support/factory/`
  - **Linux:** `$XDG_DATA_HOME/factory/` when `XDG_DATA_HOME` was nonempty,
    otherwise `~/.local/share/factory/`

Capture the old path before changing any environment. For example:

```sh
# macOS legacy default
OLD="$HOME/Library/Application Support/factory"
# Linux legacy default (run before unsetting XDG_DATA_HOME)
OLD="${XDG_DATA_HOME:-$HOME/.local/share}/factory"
```

### 2. Stop the background worker and confirm no active execution

Use the home that the worker actually uses while stopping and checking:

```sh
factory service stop
factory service status
FACTORY_HOME="$OLD" factory list
```

Also stop any foreground `factory worker` processes. Do not continue until
no task is `running` or `validating` and no executor process group is still
alive. Check for leftover executor PID files under `$OLD/logs/tasks/*.pid`
and wait for those processes to exit before touching storage.

### 3. Back up existing data

The worker must be stopped first so SQLite and log files are consistent.
Back up the entire old root, including `factory.db`, its `-wal`/`-shm`
sidecars when present, `config.toml`, logs and any other state:

```sh
cp -a "$OLD" "$OLD.backup-$(date +%Y%m%d%H%M%S)"
```

### 4. Check the destination and avoid destructive overwrites

Check whether `~/.factory/` already exists and contains data:

```sh
ls -la "$HOME/.factory" 2>/dev/null || echo "no default home yet"
```

A CLI command run after upgrading can create an empty `~/.factory/factory.db`
skeleton even before migration. If the destination is nonempty, stop and
choose which root is authoritative. Factory never merges two roots, databases
or configurations and never overwrites an existing destination automatically.
Keep the root you want, back up or move the other aside, and do not apply the
copy below over a populated destination unless you have verified the backup
and resolved the conflict.

### 5. Migrate global configuration, database and persistent data

With the destination clear and the worker stopped, copy the configuration,
database (including sidecar files if present), logs and lock directory:

```sh
mkdir -p "$HOME/.factory"
cp -a "$OLD/config.toml" "$HOME/.factory/"        # if present
cp -a "$OLD/factory.db"* "$HOME/.factory/"       # includes -wal/-shm if present
cp -a "$OLD/logs" "$HOME/.factory/"              # if present
cp -a "$OLD/locks" "$HOME/.factory/"             # if present
```

Task execution `worktrees/` are handled separately below because their paths
are persisted elsewhere. Do not blanket-move `worktrees/` and assume the
moved directories continue to work.

### 6. Account for existing Git worktrees and persisted workspace paths

Persisted workspace and Git worktree records contain absolute paths under the
old home:

- The SQLite `tasks.workspace_path` column stores the absolute workspace
  directory recorded when a task ran. `FACTORY_HOME="$OLD" factory show <TASK> --json`
  displays it.
- Each repository's `.git/worktrees/<name>/gitdir` and the worktree's `.git`
  file also record absolute paths under the old `worktrees/` directory.

Copying or moving `worktrees/` does not rewrite the SQLite rows or the Git
worktree metadata. Factory performs no automatic repair. Retained tasks and
workspaces whose absolute paths still point at the old home may fail
resume/retry/discard operations or leave the old workspace behind. Do not
assume that moving a directory repairs these absolute references.

Safe options:

- **Retain the old home (recommended when retained worktrees or
  path-dependent records exist):** keep using the old directory by explicitly
  setting `FACTORY_HOME` to its path for every CLI invocation and when
  reinstalling the service. This preserves all absolute paths and worktree
  registrations without rewriting them. No files are relocated.
- **Relocate only when no retained workspace data is needed:** before
  migrating, stop the worker and inspect tasks with workspaces
  (`FACTORY_HOME="$OLD" factory list`, then `factory show <TASK> --json`).
  Discard tasks whose retained workspaces and history are no longer needed
  (`FACTORY_HOME="$OLD" factory task discard <TASK>`), and clean up or remove
  old worktrees before relocating. Then migrate without `worktrees/` as shown
  in step 5; new tasks create worktrees under the new home. Manually editing
  SQLite `workspace_path` values and Git worktree metadata to relocate retained
  worktrees is unsupported and not done by Factory.

If no transparent relocation can be established for your retained worktrees
or path-dependent records, leave the data in place and retain the old home
through `FACTORY_HOME`.

### 7. Reinstall the background service with the intended home

Installing or reinstalling captures the resolved `FACTORY_HOME` and the
current executable path. Existing service definitions keep their previously
recorded `FACTORY_HOME` and macOS log paths until reinstalled.

- **Migrating to the default `~/.factory/`:** ensure `FACTORY_HOME` is unset
  in the shell that runs the install, then run `factory service install`. This
  rewrites the launchd plist or systemd unit with `FACTORY_HOME=$HOME/.factory`
  (and macOS log paths under `~/.factory/logs/`). Managed service locations
  and Linux `XDG_CONFIG_HOME` unit placement remain unchanged.
- **Retaining the old home:** run `FACTORY_HOME="$OLD" factory service install`
  and keep exporting `FACTORY_HOME` in the environment used by your CLI
  commands. The reinstalled service records that explicit override.

Do not run the install before the files in step 5 are in place: installation
initializes the storage layout and starts the worker.

### 8. Verify CLI and worker use the same storage

```sh
echo "${FACTORY_HOME:-$HOME/.factory}"
factory service status
factory service logs --lines 100
factory list
factory projects
factory show <TASK> --json
factory secrets list
```

Also inspect the installed definition:

```sh
# macOS
grep -A1 FACTORY_HOME ~/Library/LaunchAgents/com.codefactory.worker.plist
# Linux
grep FACTORY_HOME ~/.config/systemd/user/factory-worker.service
```

Expected results: the CLI and the service definition report the same root;
existing projects, tasks and allowlisted secrets are visible from the CLI;
worker logs show a healthy start; and new writes appear under the selected
root rather than the old one. If the CLI and worker disagree, they show
different task queues and configuration — reinstall the service from the
environment with the intended `FACTORY_HOME` (or unset it to use `~/.factory/`).

## Global executors

Named executors shared across projects are configured in
`$FACTORY_HOME/config.toml` (default `~/.factory/config.toml`):

```toml
[execution]
default_executor = "smart"

[executors.smart]
description = "Optional description shown by discovery"
command = "my-agent --model=fast"
timeout_seconds = 3600
max_attempts = 4
```

`factory init` uses a configured, defined global default when writing a new
project, referencing it with `[project] default_executor` instead of
duplicating the command. Without global executors, initialization still
writes a usable local `[executor]` template. Projects override one alias at
a time with a whole-definition `[executors.<alias>]` entry; legacy
`[executor]` sections remain supported. `factory executors` lists global
definitions outside a project and `factory executors --project <id>` lists
effective project definitions without exposing commands, environment
variables, session arguments or credentials. See
[project setup](project-setup.md#named-executors-and-global-defaults).

## Machine-wide secrets

Executor credentials are resolved by the worker from either the OS native
credential store (default) or the process environment plus an optional
user-managed plaintext env file. Values never live in the repository,
SQLite, machine TOML, generated service definitions, task logs or
validation output. The machine-local configuration is
`$FACTORY_HOME/config.toml` (default `~/.factory/config.toml`; a nonempty
`FACTORY_HOME` override is respected). The `inject` list is the executor
allowlist; projects cannot grant themselves access to machine credentials.

### Native backend (default)

An omitted `backend` or explicit `backend = "native"` preserves the OS
credential store behavior:

```toml
[secrets]
# backend = "native"   # optional; omitted means native
inject = [
    "TYPESAFE_API_KEY",
]
```

Store values with `factory secrets set <NAME>` (secure, no-echo prompt),
check them with `factory secrets list`, and delete entries with
`factory secrets remove <NAME>`. Native mode reads only the OS credential
store; environment variables and files are never consulted.

- **macOS:** entries live in the login Keychain; see the
  [macOS credential section](installation-macos.md#machine-wide-secrets-and-keychain).
- **Linux:** entries use the kernel keyring persistent cache backed by
  Secret Service; see the
  [Linux credential section](installation-linux.md#machine-wide-secrets-and-credentials)
  for headless and systemd worker details.

### Env backend (optional)

Set `backend = "env"` to avoid native credential access entirely (useful for
automatic macOS LaunchAgent / Linux systemd workers with a minimal service
environment and no interactive keychain unlock):

```toml
[secrets]
backend = "env"
env_file = "~/.factory/secrets.env"   # optional; ~ expands to your home directory
inject = ["API_KEY"]
```

`env_file` is a plaintext, read-only-to-Factory data file with ordinary
`KEY=VALUE` lines, blank lines and `#` comments. Factory never evaluates
shell syntax, sources the file, runs command substitution or discovers
project `.env` files. Example `~/.factory/secrets.env`:

```dotenv
# Owner-only permissions 0600; plaintext values are not encrypted.
API_KEY=replace-with-your-value
TELEGRAM_BOT_TOKEN=replace-with-your-bot-token
```

Precedence is per requested credential and independent for each name:
process environment first, then `env_file`. Process environment alone works
when `env_file` is omitted. A malformed, missing, unreadable, insecure or
credential-missing source fails with an actionable name-only diagnostic
(never a value or raw file line); a missing required executor credential
prevents the executor from spawning.

Security requirements and behavior in env mode:

- The file actually consumed must be owned by the current user and have
  owner-only `0600` permissions (`chmod 600`). Insecure files are rejected.
  Factory never creates, rewrites, deletes or `chmod`s user-managed
  credential files and performs no automatic migration.
- Plaintext risk: the file is protected only by filesystem ownership and
  permissions. Do not commit it, sync it insecurely or store it in the
  repository.
- Only names in `inject` reach executor processes. Env mode strips
  non-allowlisted env-file keys and credential-like inherited variables
  from the executor's child environment, while preserving operational
  variables (`PATH`, `HOME`, `FACTORY_*`, etc.). Secret values are never
  loaded into the worker's global environment or database.
- Env mode never reads, writes, probes or deletes native credentials, even
  on failure or secondary paths. `factory secrets list` is read-only and
  reports availability from the env backend (process environment then
  `env_file`) without values. `factory secrets set NAME` and
  `factory secrets remove NAME` are rejected with exit code 2 and an
  externally-managed explanation before prompting or mutating anything;
  edit the file or environment directly instead.

### Rotation, migration and rollback

Secrets are resolved immediately before each executor spawn (and each
notification delivery), so rotating a value affects the next task:
`factory secrets set NAME` in native mode, or edit `env_file` directly in
env mode. Service definitions keep only minimal operational environment
(`PATH`, `FACTORY_HOME`, `HOME` where needed, and on Linux the user bus);
file-only credentials work without native store access or interactive
unlock. Changes to the process environment visible to the worker or rules in
`[worker]` require `factory service restart`; env-file values apply on the
next resolution without reinstall.

Migration between backends is manual and lazy; switching back and forth
preserves existing credentials:

- Native to env: write the `0600` file with the required values, switch
  `backend = "env"` and optionally `env_file`. Leave native entries in place
  until you are sure you no longer need them.
- Env to native: switch `backend = "native"` (or remove `backend`). Existing
  native entries are untouched; if you never stored one natively, run
  `factory secrets set NAME` first.
- Rollback: switching back to native never deletes native credentials and
  env mode never changes or deletes the env file. Do not delete the native
  entries as part of migration if rollback is desired.

Secret values are never written to machine TOML, SQLite, generated service
units, diagnostics or logs.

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
no outbox rows, dispatcher, credential access, or HTTP traffic. The bot
token is separate from the executor `inject` allowlist and is never exposed
to executors (including via inherited environment).

- Native backend: store `telegram-bot-token` with
  `factory secrets set telegram-bot-token`.
- Env backend: provide `TELEGRAM_BOT_TOKEN` in the process environment or
  `env_file` (same precedence and file rules as other env-mode credentials).

Then test with `factory notifications test`. A missing token produces an
actionable notification-specific diagnostic and skips delivery without
blocking unrelated executor work. The token is never written to TOML,
SQLite, or logs. Notification delivery runs asynchronously inside the
background worker from the transactional SQLite outbox with bounded retries
and sanitized errors.

### Advisor notification events

Reviewed tasks enrich the existing terminal `completed` and `failed`
notifications with the Advisor outcome, reviewer alias, rounds used/allowed,
resolved and remaining blocker counts, exhaustion cause, outstanding finding
IDs with concise statements and locations, and a safe error cause. Enabling
`completed` or `failed` is enough; no new event names are required. Ordinary
unreviewed tasks keep their existing message format.

Two terminal advisory outcomes can also be selected independently, without
the matching terminal task event:

- `advisory_exhausted` — the Advisor run ended `EXHAUSTED` (strict exhaustion
  fails the task; non-strict exhaustion finalizes with warnings).
- `advisory_failed` — the Advisor run ended `ERROR` (timeout, process or
  isolation failure, or malformed/inconsistent response).

When both the matching terminal event (`completed` for a warning finalization
or `failed` for strict exhaustion/error) and the advisory outcome are
selected, HCF enqueues one combined terminal message instead of two.

Three optional intermediate events are disabled unless named explicitly:

- `advisory_started` — a review round started (includes round, rounds
  remaining and attempts remaining).
- `advisory_changes_requested` — blockers were committed and a repair
  transition actually occurred; never sent when no repair will run.
- `advisory_approved` — the review approved the candidate; approval alone
  never claims a commit, and finalization reports the real task outcome.

Example selection:

```toml
[notifications.telegram]
enabled = true
chat_id = "123456789"
events = [
  "completed",
  "failed",
  "interrupted",
  "advisory_exhausted",
  "advisory_failed",
  "advisory_started",
  "advisory_changes_requested",
]
```

Example warning-finalization terminal message (combined `completed` +
non-strict `advisory_exhausted`):

```text
✅ Task completed

Project: hcf
Task: TASK-042 — Add Telegram notifications
Status: completed
Commit: a3f82bc
Advisor status: EXHAUSTED
Reviewer: review
Rounds: 3/3
Blockers: 2 resolved, 1 remaining (3 total)
Task outcome: SUCCEEDED
Exhaustion cause: round_budget — round budget exhausted
Open findings:
- F2 [src/notifications.rs:120]: Missing retry bound for long unicode messages
Advisory result: HCF committed with warnings (commit a3f82bc); unresolved blockers remain.
Details: factory show TASK-042
```

Example strict-exhaustion failure terminal message:

```text
❌ Task failed

Project: hcf
Task: TASK-043 — Strict review task
Status: failed
Stage: advisory
Reason: advisory blockers remain after 2/2 rounds ...
Advisor status: EXHAUSTED
Reviewer: review
Rounds: 2/2
Blockers: 0 resolved, 1 remaining (1 total)
Task outcome: EXHAUSTED
Exhaustion cause: attempt_budget — attempt budget exhausted
Open findings:
- F1 [src/lib.rs:42]: Guard is bypassed on empty input
Advisory result: HCF stopped for review; no commit was created. Unresolved blockers remain.
Details: factory show TASK-043
```

Example Advisor error terminal message (`failed` + `advisory_failed`):

```text
❌ Task failed

Project: hcf
Task: TASK-044 — Review timeout
Status: failed
Stage: advisory
Advisor status: ERROR
Reviewer: review
Rounds: 0/3
Blockers: 0 resolved, 0 remaining (0 total)
Task outcome: ERROR
Advisor error: timeout — reviewer timed out; check the reviewer timeout setting and retry the task
Advisory result: HCF stopped on advisory error; no commit was created and the work is preserved for review.
Details: factory show TASK-044
```

Long finding lists are shortened to fit Telegram's 4096-character limit while
keeping the total, resolved/remaining counts, the omitted finding count and a
`factory show <task>` reference. Advisor content is redacted with the
configured secret values; raw agent output, prompts and complete
specifications are never sent. Delivery failures and retries never change the
review result or task outcome.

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
