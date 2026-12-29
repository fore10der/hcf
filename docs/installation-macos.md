# Installing HCF on macOS

This guide takes a fresh macOS machine through installing HCF, configuring a
repository, storing credentials and running the background worker as a
LaunchAgent. Return to the [installation entry point](installation.md) for
platform selection and shared configuration.

## Requirements

- macOS with `/usr/bin/sandbox-exec` (present on all supported versions).
  Restricted execution requires Seatbelt; HCF refuses to start executors
  without it instead of running unsandboxed.
- Command line developer tools (make, C compiler, Git).
- Rust and Cargo to build from source.
- Git (`git --version` should report a version).
- A compatible executor command and any tooling it needs (see
  [project setup](project-setup.md)). OMP and Jevstice are the default
  template, not mandatory dependencies.

Check the sandbox binary:

```sh
test -x /usr/bin/sandbox-exec && echo "sandbox-exec OK"
```

Expected output: `sandbox-exec OK`. If it is missing, this is not a
supported macOS installation; HCF cannot enforce executor permissions.

## Install build tools and Rust

Install the Xcode command line tools (provides `git`, `make`, and the C
compiler):

```sh
xcode-select --install
```

Install Rust with rustup (or use an existing Rust toolchain):

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
rustc --version
cargo --version
```

Verify Git:

```sh
git --version
```

## Get the source and build

Enter your HCF source checkout (clone the HCF repository if you do not
already have it) and confirm it is a Git checkout:

```sh
cd /path/to/code-factory
git rev-parse --is-inside-work-tree   # expect: true
```

Build and install:

```sh
cargo install --path .
```

Ensure Cargo's bin directory is on your `PATH` and verify the binary:

```sh
export PATH="$HOME/.cargo/bin:$PATH"
command -v factory
factory --help
```

`command -v factory` should print a path (commonly
`/Users/<you>/.cargo/bin/factory`). `factory --help` should list `init`,
`submit`, `worker`, `Service`, `Secrets` and the other commands.

## Configure a repository

```sh
cd ~/src/my-repo        # any Git repository
factory init            # registers the repo, writes .factory/config.toml
$EDITOR .factory/config.toml
factory projects        # confirm registration
```

`factory init` never overwrites an existing `.factory/config.toml`.
Review `[executor] command` and configure validation commands in the
existing `[validation]` section. The example includes local permissions only
when no global `[permissions]` section exists; `factory init` omits that local
section whenever a global section is present. For example:

```toml
[project]
name = "career-ops"
base_branch = "main"

[executor]
command = "omp --print --mode=json --no-extensions -e \"$HOME/.omp/jevstice\" --no-lsp"
timeout_seconds = 28800
max_attempts = 10

[executor.session]
mode = "persistent"
start_args = '--session-dir="$FACTORY_SESSION_DIR"'
resume_args = '--resume="$FACTORY_SESSION_PATH"'

[validation]
commands = ["cargo test"]
timeout_seconds = 3600

[permissions]
allow = ["file_write", "network"]
```

See [project setup](project-setup.md) for every option and permission.
Registration checks:

```sh
factory projects
factory list
```

## Storage on macOS

All persistent state lives under:

```text
~/.factory/
```

A nonempty `FACTORY_HOME` overrides the root on macOS and is used directly;
an unset or empty value selects `~/.factory/`. `XDG_DATA_HOME` does not
affect Factory storage.

| Path | Purpose |
| --- | --- |
| `factory.db` | SQLite inbox, projects, tasks, attempts, events, structured task logs, notifications |
| `config.toml` | Machine-local global executors and defaults, global permissions, secret allowlist, Telegram and worker concurrency configuration |
| `worktrees/<project>/<task>/` | Per-task workspace, immutable specification, `session/` storage and worktree |
| `logs/lifecycle.log` | Durable pause/resume/retry/discard transition log |
| `logs/tasks/<task>.log` | Legacy task logs (migrated idempotently into SQLite) |
| `logs/worker.log`, `logs/worker.err.log` | launchd worker stdout/stderr logs |

`FACTORY_HOME=/some/dir` overrides the root on macOS (used by tests and
non-standard installs). The CLI and the LaunchAgent worker must resolve the
same storage root; `factory service install` embeds the resolved
`FACTORY_HOME` in the plist so they match. An existing LaunchAgent keeps its
previously recorded `FACTORY_HOME` until you reinstall it with
`factory service install`.

If you have data in the legacy `~/Library/Application Support/factory/`
location, see [Migrating existing installations](installation.md#migrating-existing-installations).
HCF does not move or import legacy data automatically.

## Machine-wide secrets and Keychain

Credentials live either in the macOS Keychain (default native backend) or
in a user-managed plaintext env file (optional env backend), never in the
repository and never in the generated LaunchAgent plist. The machine
configuration is `~/.factory/config.toml` (or `$FACTORY_HOME/config.toml`):

```toml
[secrets]
# backend = "native"   # omitted or "native" = macOS Keychain (default)
# For automatic LaunchAgent workers without Keychain access:
# backend = "env"
# env_file = "~/.factory/secrets.env"
inject = [
    "TYPESAFE_API_KEY",
]

[worker]
max_concurrent_tasks = 1
```

`max_concurrent_tasks` (default 1) caps how many tasks the worker executes
at the same time across all projects; positive integers only, read at
worker startup, changes apply on restart. An invalid value fails worker
startup (exit 2); secret resolution and notifications keep working from
the same file until it is fixed.

### Native backend (Keychain, default)

Store a secret with a no-echo prompt, verify availability, and remove it:

```sh
factory secrets set TYPESAFE_API_KEY
factory secrets list
factory secrets remove TYPESAFE_API_KEY
```

`factory secrets list` reports each configured name with `available`,
`missing`, or `unavailable` without values. Native values are resolved
immediately before each executor spawn; rotate with `factory secrets set
NAME` again. Native mode never consults environment variables or files.

Unlock the login Keychain before starting a background worker (the default
macOS login Keychain is normally unlocked by login). If the Keychain is
locked or access is denied, `factory secrets list` reports `unavailable`
and tasks that require the secret fail at `executor_startup` naming the
secret. The LaunchAgent runs as your user and reads the same Keychain
entries.

### Env backend (optional, no Keychain access)

For automatic LaunchAgent workers with a minimal environment, set
`backend = "env"` and optionally `env_file` (an omitted `env_file` uses the
process environment alone):

```toml
[secrets]
backend = "env"
env_file = "~/.factory/secrets.env"
inject = ["API_KEY"]
```

`~` expands to your home directory. Create the file yourself with ordinary
plaintext `KEY=VALUE` lines (blank lines and `#` comments allowed; no shell
evaluation, sourcing or command substitution):

```dotenv
API_KEY=replace-with-your-value
TELEGRAM_BOT_TOKEN=replace-with-your-bot-token
```

- The file actually consumed must be owned by the current user and have
  owner-only permissions `0600` (`chmod 600`). Insecure, missing, unreadable
  or malformed files are rejected with sanitized diagnostics.
- Plaintext risk: values are not encrypted and are protected only by file
  permissions. Never commit the file or store it in the repository.
- Each requested credential resolves process environment first, then
  `env_file`. Only names in `inject` reach executors; non-allowlisted file
  keys and credential-like inherited variables are stripped from executor
  environments. `TELEGRAM_BOT_TOKEN` is never exposed to executors.
- Env mode never reads, writes, probes or deletes Keychain entries, even on
  failure. Factory never creates, rewrites, deletes or `chmod`s the env
  file and never migrates automatically.
- `factory secrets list` is read-only and reports env-backend availability
  without values. `factory secrets set NAME` and `factory secrets remove
  NAME` exit 2 with an externally-managed explanation before prompting or
  mutating; edit the file instead.
- The LaunchAgent definition contains only `PATH`, `FACTORY_HOME` and
  log paths — never the env file path or secret values. File-only
  credentials work without unlocked Keychain or interactive shells.

### Rotation, migration and rollback

Env-file changes apply on the next executor spawn (per-execution
resolution); native values apply after `factory secrets set NAME` on the
next spawn. Change the worker's process environment or service settings
with `factory service install` / `factory service restart`. To migrate from
Keychain to env, create the `0600` file, switch `backend = "env"` and
optionally `env_file`, and leave Keychain entries in place. To migrate back
or roll back, set `backend = "native"` (or remove `backend`); existing
Keychain entries are preserved because env mode never touched them. Keep
the env file until you have verified native resolution, and never delete
Keychain entries solely to complete migration.

Telegram notification configuration and testing are shared across platforms.
Env mode uses `TELEGRAM_BOT_TOKEN` in the process environment or env file,
separate from `inject`, while native mode keeps `telegram-bot-token`; see
[Telegram notifications](installation.md#telegram-notifications).

## Install the background service

The background worker is a launchd LaunchAgent:

```sh
factory service install
factory service status
factory service logs
```

`factory service install` resolves the current `factory` executable, creates
the storage layout under the resolved Factory home (default `~/.factory/`),
writes `~/Library/LaunchAgents/com.codefactory.worker.plist`, and loads it
with `launchctl`. The plist runs `factory worker`, starts at login
(`RunAtLoad`), restarts after unexpected failures (`KeepAlive` with
`SuccessfulExit=false`), and sets `PATH` and the resolved `FACTORY_HOME`
(plus worker log paths under that home). Reinstalling updates the plist with
the home resolved at install time; an existing plist keeps its previously
recorded `FACTORY_HOME` until you reinstall.

Managed commands:

```sh
factory service install    # write/reload the plist and start the agent
factory service start      # kickstart the agent
factory service stop       # bootout the agent (stays stopped)
factory service restart    # restart the worker
factory service status     # launchctl print output
factory service logs       # tail worker.log and worker.err.log
factory service logs --lines 200
```

The LaunchAgent uses a single `com.codefactory.worker` label; reinstalling
replaces the definition and reloads the agent without creating duplicates.
If you change your `PATH`, reinstall the service so the plist captures the
new `PATH` (executor commands resolve with the worker's `PATH`).

To inspect launchd directly:

```sh
launchctl print "gui/$(id -u)/com.codefactory.worker"
```

To run in the foreground instead (skip the service):

```sh
factory worker --poll-seconds 5
```

`Ctrl-C` or SIGTERM stops the foreground worker; an active executor process
group and its descendants are terminated on shutdown.

## Verification checklist

1. **Sandbox enforcement:**
   ```sh
   test -x /usr/bin/sandbox-exec && echo "sandbox-exec OK"
   /usr/bin/sandbox-exec -p '(version 1)(allow default)' /bin/true && echo "seatbelt OK"
   ```
   Both commands should succeed. To verify HCF refuses unsandboxed runs,
   `FACTORY_SANDBOX=0 factory worker` will fail a submitted task at
   `permission_enforcement` with a sandbox diagnostic.
2. **Binary and project:**
   ```sh
   command -v factory
   factory --help
   factory projects
   ```
3. **Credentials:**
   ```sh
   factory secrets set TYPESAFE_API_KEY
   factory secrets list
   ```
4. **LaunchAgent:**
   ```sh
   factory service install
   factory service status
   factory service logs --lines 100
   ```
   Status should show the loaded/running worker
   (`launchctl print "gui/$(id -u)/com.codefactory.worker"` shows full
   details) and logs should include the worker start message.

## Troubleshooting on macOS

### Sandbox unavailable or task fails at `permission_enforcement`

- Verify `/usr/bin/sandbox-exec` exists and is executable:
  `test -x /usr/bin/sandbox-exec && echo OK`.
- Check `FACTORY_SANDBOX` is not set to `0` in the worker's environment or
  the plist.
- A permission denial from an executor command appears as
  "Operation not permitted". Add the operation (`network`, `subprocess`, or
  `file_write`) to the `allow` array under `[permissions]` in the applicable
  project or global configuration only when appropriate; Git metadata and
  `.factory` writes remain denied regardless.
- There is no unsandboxed fallback.

### Executor or commands not found (`executor_startup`)

launchd starts with a minimal environment. `factory service install` writes
the `PATH` it sees into the plist, including `/opt/homebrew/bin`,
`/usr/local/bin`, `/usr/bin`, `/bin` and your current `PATH`. If an executor
command works in your terminal but fails from the service:

```sh
echo "$PATH"               # check the command is reachable
factory service install    # capture the current PATH into the plist
factory service restart
factory service logs --lines 200
```

Using an absolute path in `[executor] command` is the most reliable fix.

### Keychain errors and missing secrets

- Run `factory secrets list` to see `available`, `missing`, or `unavailable`.
- Native backend: if `unavailable`, unlock the login Keychain (Keychain
  Access app or `security unlock-keychain`) and retry; if `missing`, run
  `factory secrets set <NAME>`. Environment variables and files are never
  consulted as a fallback.
- Env backend (`backend = "env"`): confirm the file exists, is owned by you
  with owner-only `0600` permissions, and defines the name, or export the
  variable in the worker's environment. `factory secrets set`/`remove` are
  rejected (exit 2) by design; edit the file directly. Env mode never
  touches Keychain entries.
- Confirm the secret name is listed in `$FACTORY_HOME/config.toml` under
  `[secrets] inject` (and `TELEGRAM_BOT_TOKEN` in the env file/environment
  for env-mode Telegram notifications).
- A task fails at `executor_startup` naming the missing secret or env-file
  problem; values and raw secret file lines are never printed or stored in
  SQLite or logs.

### LaunchAgent registration or startup failures

```sh
factory service status
launchctl print "gui/$(id -u)/com.codefactory.worker"
factory service logs --lines 200
```

- Reinstall with `factory service install` to rewrite/reload the plist if it
  is missing or stale (`~/Library/LaunchAgents/com.codefactory.worker.plist`).
- The service must run in your logged-in GUI session; SSH sessions may not
  have a `gui/<uid>` domain. Log in locally or run `factory worker` in the
  foreground.
- If status reports not running, inspect `worker.err.log` and fix the error
  reported there (usually a missing command, config problem, or unavailable
  sandbox).

### Files and permissions

- Ensure `~/.factory/` (or `$FACTORY_HOME`) is writable by your user. Do not
  run HCF with `sudo`.
- Check the repository and its `.factory/config.toml` are readable by your
  user, and the worktree parent directory is writable.
- SQLite errors usually mean the storage directory is read-only, full, or
  owned by another user. Fix ownership/permissions and retry.

See also the [shared troubleshooting guide](troubleshooting.md) and
[project setup](project-setup.md).
