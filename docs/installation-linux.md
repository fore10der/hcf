# Installing HCF on Linux

This guide takes a fresh Linux machine through installing HCF, configuring a
repository, storing credentials and running the background worker as a
systemd **user** service. Return to the [installation entry point](installation.md)
for platform selection and shared configuration.

HCF runs as your current user; package installation is the only step that
uses `sudo`. HCF never installs a system-wide service, never requires root
to manage the worker, and never falls back to another daemon manager.

## Requirements

- Linux with:
  - Bubblewrap (`bwrap`) for mandatory sandboxing.
  - seccomp filter support in the kernel (`CONFIG_SECCOMP` and
    `CONFIG_SECCOMP_FILTER`) and unprivileged user namespaces (or a working
    Bubblewrap system profile).
  - The systemd user manager (`systemctl --user`) for background operation.
    Foreground `factory worker` and unrelated CLI commands work without a
    systemd user manager.
  - A Secret Service implementation (for example `gnome-keyring`) and the
    kernel keyring for native credential storage.
- Git (`git --version`).
- Rust and Cargo to build from source.
- A compatible executor command and any tooling it needs (see
  [project setup](project-setup.md)). OMP and Jevstice are the default
  template, not mandatory dependencies.

### Ubuntu 24.04 packages

Build-time requirements (needed to compile HCF):

```sh
sudo apt-get update
sudo apt-get install -y build-essential pkg-config libdbus-1-dev git curl
```

Runtime requirements (needed to run HCF, the sandbox, credentials and the
systemd user service):

```sh
sudo apt-get install -y bubblewrap dbus-user-session dbus libdbus-1-3 gnome-keyring keyutils systemd
```

### Fedora packages

Build-time requirements:

```sh
sudo dnf install -y gcc make pkgconf-pkg-config dbus-devel git curl
```

Runtime requirements:

```sh
sudo dnf install -y bubblewrap dbus dbus-broker dbus-libs gnome-keyring keyutils systemd
```

If you both build and run on the same machine, install both sets. The
`libdbus-1-dev`/`dbus-devel` packages provide the D-Bus headers and the
`libdbus-1-3`/`dbus-libs` packages provide the runtime library used by
Secret Service; `pkg-config`/`pkgconf-pkg-config` lets Cargo find them.

## Install Rust

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
rustc --version
cargo --version
```

## Verify host prerequisites

Run these checks before installing the binary. Each shows the expected
outcome.

### Toolchain and Git

```sh
rustc --version && cargo --version
git --version
```

Each should print a version.

### Bubblewrap functionality and namespaces

```sh
command -v bwrap
bwrap --version
bwrap --ro-bind / / --dev /dev --unshare-net /bin/true && echo "Bubblewrap namespaces OK"
```

The last command must print `Bubblewrap namespaces OK`. Binary presence
alone is not enough: HCF probes Bubblewrap, namespaces and seccomp before
every executor start and refuses to run if the probe fails.

Check namespace limits:

```sh
sysctl user.max_user_namespaces
```

A value greater than `0` is required. On Ubuntu 24.04 also check the
AppArmor unprivileged user namespace restriction:

```sh
sysctl kernel.apparmor_restrict_unprivileged_userns
```

If the value is `1` and Bubblewrap fails with a namespace error, either
install/configure an AppArmor profile that allows Bubblewrap to create user
namespaces (preferred where available) or relax the host-wide restriction:

```sh
echo 'kernel.apparmor_restrict_unprivileged_userns = 0' | sudo tee /etc/sysctl.d/99-hcf-userns.conf
sudo sysctl --system
```

Then repeat the `bwrap --ro-bind / / --dev /dev --unshare-net /bin/true` check. This
changes a host security setting; choose the profile approach if you need
the restriction enabled. On Fedora, check `sysctl user.max_user_namespaces`
and raise it via `/etc/sysctl.d/` only if it is `0`.

### Seccomp

```sh
grep -E '^CONFIG_SECCOMP(_FILTER)?=' "/boot/config-$(uname -r)"
```

Expected:

```text
CONFIG_SECCOMP=y
CONFIG_SECCOMP_FILTER=y
```

If `/boot/config-$(uname -r)` is unavailable, check
`zcat /proc/config.gz | grep -E '^CONFIG_SECCOMP(_FILTER)?='` (where
available) or your kernel provider's config. HCF installs a seccomp filter
through Bubblewrap on every executor start and fails with an actionable
error if the kernel cannot install it.

### systemd user manager

```sh
systemctl --user show-environment >/dev/null && echo "systemd user manager OK"
```

Expected output: `systemd user manager OK`. Run this from a normal
systemd-logind login session (not `su`/`sudo` without a session bus). If it
fails, see [Troubleshooting](#troubleshooting-linux). Check whether lingering
is enabled (it is optional and never enabled automatically):

```sh
loginctl show-user "$USER" -p Linger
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

`command -v factory` should print a path such as
`/home/<you>/.cargo/bin/factory`; `factory --help` lists the CLI commands.
The same executable provides the CLI, the MCP server and the worker.

## Configure a repository

```sh
cd ~/src/my-repo        # any Git repository
factory init            # registers the repo, writes .factory/config.toml
$EDITOR .factory/config.toml
factory projects        # confirm registration
```

`factory init` never overwrites an existing `.factory/config.toml`.
Review `[executor] command` and set validation commands in `[validation]`,
for example:

```toml
[validation]
commands = ["cargo test"]
```

Existing projects work unchanged on Linux; there are no platform-specific
configuration keys or CLI flags. The default `factory init` template invokes
`omp`; point `command` at any harness that reads stdin, works in the
assigned directory and exits with a status. If no global `[permissions]`
section exists, the local template includes
`allow = ["file_write", "network"]`; if a global section is present,
including an empty `allow = []`, initialization omits the local section.
Protected Git metadata and credential paths remain denied regardless of
`allow`. See [project setup](project-setup.md) for precedence and examples.

Registration verification:

```sh
factory projects
factory list
```

## Storage on Linux

Storage resolves in this order:

1. A nonempty `FACTORY_HOME`.
2. `~/.factory`.

An unset or empty `FACTORY_HOME` selects `~/.factory/`. `XDG_DATA_HOME` is
not used for Factory storage; it is ignored when resolving the storage root.
`XDG_CONFIG_HOME` still controls systemd user unit placement (see below).

All persistent state lives under that single root:

| Path | Purpose |
| --- | --- |
| `factory.db` | SQLite inbox, projects, tasks, attempts, events, structured task logs, notifications |
| `config.toml` | Machine-local global executors and defaults, global permissions, secret allowlist, Telegram notifications, worker concurrency |
| `worktrees/<project>/<task>/` | Per-task workspace, immutable specification, `session/` storage and worktree |
| `logs/lifecycle.log` | Durable pause/resume/retry/discard transition log |
| `logs/tasks/<task>.log` | Legacy task logs (migrated idempotently into SQLite) |

The CLI and the systemd worker resolve the same state: `factory service
install` writes the resolved absolute `FACTORY_HOME` into the unit. Verify
the effective path with:

```sh
echo "${FACTORY_HOME:-$HOME/.factory}"
```

`factory init`/other CLI commands and the worker use the same root; if you
change `FACTORY_HOME`, reinstall the service (`factory service install`)
so the unit is updated. An existing unit keeps its previously recorded
`FACTORY_HOME` until reinstalled.

If you have data in a legacy Linux location (`~/.local/share/factory/` or
`$XDG_DATA_HOME/factory/`), see
[Migrating existing installations](installation.md#migrating-existing-installations).
HCF does not move, discover or import legacy data automatically.

## Machine-wide secrets and credentials

Credentials are resolved from either the OS native credential store
(default) or an optional user-managed plaintext env file plus process
environment. Values are never stored in the repository, plaintext TOML,
SQLite, logs or the generated systemd unit.

The machine-local configuration is `$FACTORY_HOME/config.toml`
(default `~/.factory/config.toml`; a nonempty `FACTORY_HOME` override is
respected):

```toml
[secrets]
# backend = "native"   # omitted or "native" = kernel keyring + Secret Service
# For minimal/headless systemd workers without native credential access:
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
worker startup, changes apply on restart (restart the service after
editing). An invalid value fails worker startup (exit 2); secret
resolution and notifications keep working from the same file until it is
fixed.

### Native backend (default)

Linux uses the existing native credential abstraction backed by the kernel
keyring persistent cache and Secret Service (the keyring crate is built
with `linux-native-sync-persistent` and `crypto-rust`):

```sh
factory secrets set TYPESAFE_API_KEY   # no-echo prompt
factory secrets list                   # shows available / missing / unavailable
factory secrets remove TYPESAFE_API_KEY
```

`factory secrets list` never prints values. Native values are resolved
immediately before each executor spawn, so rotation applies to the next
task without reinstalling the service. Native mode reads only the OS
credential store; environment variables and files are never used as a
fallback.

### Env backend (optional, no native credential access)

Set `backend = "env"` for a systemd worker with a minimal environment, no
unlocked Secret Service/keyring and no interactive shell. `env_file` is
optional; omit it to use the process environment alone.

```toml
[secrets]
backend = "env"
env_file = "~/.factory/secrets.env"
inject = ["API_KEY"]
```

`~` expands to your home directory. Create the file yourself with ordinary
plaintext `KEY=VALUE` lines (blank lines and `#` comments allowed; no shell
evaluation, sourcing or command substitution). Example
`~/.factory/secrets.env`:

```dotenv
API_KEY=replace-with-your-value
TELEGRAM_BOT_TOKEN=replace-with-your-bot-token
```

Per requested credential, resolution checks the process environment first
and then `env_file`. Missing credentials fail with an actionable name-only
diagnostic; a missing required executor credential prevents spawn.

- The file actually consumed must be owned by the current user and have
  owner-only permissions `0600` (`chmod 600`). Insecure, missing, unreadable
  or malformed files are rejected with sanitized diagnostics.
- Plaintext risk: the file is not encrypted and is protected only by
  filesystem permissions. Do not commit it to the repository.
- Only names in `inject` are injected into executors. Env mode removes
  non-allowlisted env-file keys and credential-like inherited variables
  from the executor child environment while preserving operational
  variables (`PATH`, `HOME`, `FACTORY_*`, etc.). `TELEGRAM_BOT_TOKEN` is
  never exposed to executors.
- Env mode never reads, writes, probes or deletes native credentials, even
  on failure or secondary paths. Factory never creates, rewrites, deletes
  or `chmod`s the env file and never migrates automatically.
- `factory secrets list` is read-only and reports availability from process
  environment then `env_file` without values. `factory secrets set NAME`
  and `factory secrets remove NAME` exit 2 with an externally-managed
  explanation before prompting or mutating; edit the file directly.

### Rotation, migration and rollback

Env-file values are resolved immediately before each executor spawn, so
editing the file affects the next task without reinstalling the service.
Native rotation uses `factory secrets set NAME`. Changes to the worker's
process environment or `[worker]` settings require `factory service
restart`. To migrate from native credentials to env, create the `0600` file,
switch `backend = "env"` and optionally `env_file`, and do not delete native
entries. To migrate back or roll back, set `backend = "native"` (or remove
`backend`); native entries remain intact because env mode never modified
them. Keep the file until native resolution is verified.

### Worker access and headless limitations (native backend)

`factory service install` writes `DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/<uid>/bus`
and the resolved `FACTORY_HOME`/`PATH` into the user unit. The systemd
unit never contains secret names, values or the env file path. With
`backend = "env"`, file-only credentials work in the minimal service
environment without D-Bus, Secret Service, kernel keyring or interactive
prompts. Native mode uses the kernel persistent keyring cache for headless
retrieval and reaches Secret Service through the user session bus when it
needs to reload or persist an entry.

- The native credential store requires an unlocked Secret Service (for
  example `gnome-keyring`) for persistence across reboots, and a reachable
  session bus for `factory secrets set`/Secret Service operations.
- On a headless machine, unlock the keyring service before setting or
  reading native secrets, for example:
  ```sh
  read -rsp 'Keyring password: ' KEYRING_PASSWORD; echo
  printf '%s' "$KEYRING_PASSWORD" | gnome-keyring-daemon --unlock
  unset KEYRING_PASSWORD
  ```
- In native mode, if the Secret Service or D-Bus session is unavailable,
  CLI operations report `unavailable` and tasks requiring a configured
  secret fail explicitly at `executor_startup` naming the secret. There is
  no native-mode plaintext/file/environment fallback; select
  `backend = "env"` explicitly to use the env file/process environment.
- A native secret that has not been stored shows as `missing`; run
  `factory secrets set <NAME>` as your user.
- Telegram notification configuration and testing are shared across
  platforms; env mode uses `TELEGRAM_BOT_TOKEN` in the process environment
  or env file, separate from `inject`, while native mode keeps
  `telegram-bot-token`. See
  [Telegram notifications](installation.md#telegram-notifications).

### Native credential integration tests

The ordinary test suite is designed to use synthetic credentials and controlled
dependencies instead of native credentials or Telegram requests. The dedicated
real Linux native credential integration test is explicitly opt-in:

```sh
FACTORY_REQUIRE_LINUX_INTEGRATIONS=1 cargo test --locked --test linux_credentials -- --nocapture
```

This mode uses the real native credential store, including a separate-child
retrieval and CLI checks, and requires an unlocked Secret Service/D-Bus
session. It fails if those prerequisites are unavailable. Without the opt-in,
the integration test is skipped; the forced-unavailable regression checks
remain available. The test removes its temporary credential during cleanup.


## Install the background service

The Linux background worker is a systemd **user** service named
`factory-worker.service`. Default unit path:

```text
~/.config/systemd/user/factory-worker.service
```

(When `XDG_CONFIG_HOME` is nonempty, the unit is written under
`$XDG_CONFIG_HOME/systemd/user/factory-worker.service`.)

```sh
factory service install
```

`factory service install` resolves the current `factory` executable and
resolved `FACTORY_HOME`, creates the storage and unit directories, writes
the unit, runs `systemctl --user daemon-reload`, enables
`factory-worker.service` (login startup via `WantedBy=default.target`) and
restarts it to start or apply the new definition. It runs without root and
does not create duplicate units or workers; reinstalling applies changed
executable paths, `FACTORY_HOME` or `PATH`.

The generated unit contains:

- `ExecStart=<resolved factory executable> worker`
- `Restart=on-failure`, `RestartSec=5`, `KillMode=control-group`,
  `TimeoutStopSec=30`
- `Environment="FACTORY_HOME=<resolved root>"`,
  `Environment="PATH=<captured PATH>"`,
  `Environment="DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/<uid>/bus"`
- `StandardOutput=journal`, `StandardError=journal`
- `[Install] WantedBy=default.target`

It never contains secret names or secret values.

Managed commands:

```sh
factory service install              # write/reload unit, enable and start
factory service start                # systemctl --user start factory-worker.service
factory service stop                 # stop and keep stopped (no restart)
factory service restart              # restart the worker
factory service status               # systemctl --user status output
factory service logs                 # recent journal entries (default 40 lines)
factory service logs --lines 200     # recent N journal entries
```

The service auto-starts at login. `Restart=on-failure` restarts the worker
after unexpected failure while an explicit `factory service stop` stays
stopped. To inspect or follow logs directly:

```sh
journalctl --user -u factory-worker.service -n 80 --no-pager
journalctl --user -u factory-worker.service -f
factory logs TASK-001 --follow       # application task execution logs
```

Worker stdout and stderr go to journald. Factory still records structured
task logs in SQLite, per-task logs via `factory logs`, and lifecycle
transitions in `$FACTORY_HOME/logs/lifecycle.log`.

### Optional login-independent startup (lingering)

By default the systemd user manager and enabled user services start when
you log in. To keep the worker running without an active login session,
enable lingering explicitly as yourself (HCF never enables it
automatically):

```sh
loginctl enable-linger "$USER"
loginctl show-user "$USER" -p Linger   # expect Linger=yes
```

Disable it with `loginctl disable-linger "$USER"`. Lingering has security
and operational implications; enable it only when you want user services
to start at boot without a login session. Lingering alone does not unlock
an interactive keyring daemon; see credential limitations above.

### Foreground worker

To run without systemd (useful while learning or when no systemd user
manager is available):

```sh
factory worker --poll-seconds 5
```

`Ctrl-C` or SIGTERM stops it; an active executor process group and its
descendants are terminated on shutdown. Foreground execution and unrelated
CLI commands never require systemd, and no automatic daemon fallback is
started.

## Verify the background worker

1. Confirm the unit and manager state:

   ```sh
   systemctl --user is-enabled factory-worker.service   # expect: enabled
   systemctl --user is-active factory-worker.service     # expect: active
   factory service status
   factory service logs --lines 60
   ```

   Worker logs should include the startup message.

2. Confirm sandbox enforcement on a real task (fresh machine quick smoke
   test). Create a temporary repository with a deterministic mock executor:

   ```sh
   mkdir -p /tmp/hcf-linux-smoke && cd /tmp/hcf-linux-smoke
   git init -b main
   git config user.email test@example.invalid
   git config user.name Test
   printf 'base\n' > README.md
   git add README.md && git commit -m base
   factory init
   cat > .factory/config.toml <<'EOF'
   [project]
   name = "hcf-linux-smoke"
   base_branch = "main"

   [executor]
   command = "printf 'implemented\\n' > smoke.txt"
   timeout_seconds = 60
   max_attempts = 2

   [validation]
   commands = ["test -f smoke.txt"]
   timeout_seconds = 60
   runner = "generic"

   [permissions]
   allow = ["file_write", "network"]
   EOF
   printf '# Smoke task\n\nCreate smoke.txt.\n' > spec.md
   factory submit spec.md
   ```

   The background worker claims the task within its poll interval (5
   seconds), creates the worktree, executes the sandboxed mock command,
   runs validation and commits on branch `factory/<task-id>-smoke-task`.
   Check the returned task ID:

   ```sh
   factory list
   factory show TASK-001
   factory logs TASK-001
   ```

   Expected: state `completed`, outcome `SUCCEEDED`, validation `PASS`,
   and a commit on the factory branch. A failing sandbox or unavailable
   enforcement instead fails the task at `permission_enforcement` with an
   actionable diagnostic — never an unsandboxed success.

3. Verify refusal behavior. Stop the background worker first so it does not
   claim the refusal task:

   ```sh
   factory service stop
   FACTORY_SANDBOX=0 factory worker
   ```

   In a second terminal, submit a task while that foreground worker runs:

   ```sh
   cd /tmp/hcf-linux-smoke
   printf '# Refusal task\n\nRun the mock executor again.\n' > refusal.md
   factory submit refusal.md
   ```

   The worker must fail the task at `permission_enforcement` with a
   diagnostic naming `FACTORY_SANDBOX=0`; there is no unrestricted fallback
   and the executor never starts. Inspect the returned task ID with
   `factory show`, then stop the foreground worker with Ctrl-C and restart
   the background service with `factory service start`.

## Troubleshooting on Linux

### `systemctl` missing or systemd user manager inaccessible

If `factory service` reports `systemctl` was not found:

```sh
command -v systemctl
sudo apt-get install -y systemd     # Ubuntu/Debian
sudo dnf install -y systemd         # Fedora
```

If it reports the systemd user manager or user session is not accessible
(for example "Failed to connect to bus"):

```sh
echo "XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR"
echo "DBUS_SESSION_BUS_ADDRESS=$DBUS_SESSION_BUS_ADDRESS"
systemctl --user show-environment >/dev/null && echo OK
```

- Log in through systemd-logind (console, display manager or `ssh` with a
  proper logind session); `su`/`sudo` from another user typically lacks the
  user manager bus.
- Ensure `XDG_RUNTIME_DIR=/run/user/$(id -u)` exists and is owned by you
  with mode `0700`.
- Ensure the user bus exists at `unix:path=/run/user/$(id -u)/bus`.
- For headless startup without login, explicitly enable lingering
  (`loginctl enable-linger "$USER"`); HCF never enables it automatically.
- If systemd user services are unavailable or unwanted, use
  `factory worker` in the foreground. HCF never starts another daemon as a
  fallback.

### Bubblewrap is missing or missing from the worker

```sh
command -v bwrap
bwrap --version
```

Install `bubblewrap` (commands above). If it works in your terminal but the
service fails, the unit's captured `PATH` cannot find `bwrap`. Reinstall
the service after fixing `PATH` (`factory service install`), or install
Bubblewrap into a standard directory included in the unit (`/usr/bin`).
The worker error names `Bubblewrap (bwrap) was not found on PATH`. Binary
presence alone is insufficient: HCF also probes namespaces and seccomp and
refuses startup if the probe fails.

### Restricted namespaces / sandbox initialization failures

Symptoms include `required namespace creation failed` or Bubblewrap errors
such as "Creating new namespace failed" / "setting up uid map: Permission
denied".

- Test directly:
  ```sh
  bwrap --ro-bind / / --dev /dev --unshare-net /bin/true && echo OK
  ```
- Ubuntu 24.04: check
  `sysctl kernel.apparmor_restrict_unprivileged_userns`. If it is `1`, use
  an AppArmor profile that permits Bubblewrap, or set it to `0` via
  `/etc/sysctl.d/` as shown in
  [Verify host prerequisites](#verify-host-prerequisites).
- Fedora: check `sysctl user.max_user_namespaces`; if `0`, set a positive
  value in `/etc/sysctl.d/` and run `sudo sysctl --system`.
- Containers or restricted VMs may disallow user/mount namespaces; HCF
  refuses executor startup there rather than falling back. Run HCF on a
  host/VM that supports unprivileged namespaces, or use `factory worker` in
  a capable environment.

### Seccomp enforcement failures

Symptoms include `seccomp filter installation failed` or Bubblewrap
rejecting `--seccomp`.

- Check `CONFIG_SECCOMP=y` and `CONFIG_SECCOMP_FILTER=y` as shown above.
- Verify `bwrap --help` supports `--seccomp` (a reasonably recent
  Bubblewrap; upgrade the `bubblewrap` package).
- Do not set `FACTORY_SANDBOX=0`: it deliberately blocks executor startup
  with a diagnostic. A failed sandbox initialization never permits
  unrestricted execution.

### Credential errors and headless limitations

- `factory secrets list` reports `missing` (not available), `unavailable`
  (native Secret Service/D-Bus/keyring unavailable, or env file missing,
  malformed, unreadable or insecure), or `available`.
- Native backend: run `factory secrets set <NAME>` as the same user that
  runs the worker. Ensure `gnome-keyring` (or another Secret Service
  provider) is installed and unlocked, and that the user session bus is
  present at `/run/user/$(id -u)/bus`.
- Env backend (`backend = "env"`): verify the `0600` current-user-owned
  `env_file` exists and defines the credential, or export it in the
  worker's process environment; edit the file directly since CLI set/remove
  are read-only in env mode. File-only credentials need no D-Bus, Secret
  Service, kernel keyring or interactive shell.
- Headless machines in native mode: unlock the keyring daemon explicitly
  (example above). The kernel persistent keyring caches retrieved values
  for the systemd worker, but Secret Service is the persistence layer;
  without it, storing and reloading credentials fails explicitly.
- `keyctl show` (from the `keyutils` package) can help inspect kernel
  keyring state without exposing values. Never put secret values in unit
  files, TOML, SQLite, task logs or validation output — HCF never writes
  them there. In env mode, plaintext values live only in your owner-only
  `env_file` (or process environment); tasks fail with a sanitized
  diagnostic naming the secret or file problem if resolution fails.

### Terminal vs worker PATH differences

`factory service install` captures your `PATH` at install time, prepending
`~/.local/bin`, `~/.cargo/bin`, `/usr/local/bin`, `/usr/bin` and `/bin`.
If an executor command or its tools work in your terminal but fail from the
service:

```sh
command -v <executor-command>
factory service install    # recapture PATH
factory service restart
factory service logs --lines 200
```

Use an absolute path in `[executor] command` if it lives outside the
captured directories. Reinstall the service after moving the `factory`
binary or changing `FACTORY_HOME`.

### Service startup failures

```sh
factory service status
journalctl --user -u factory-worker.service -n 200 --no-pager
factory service logs --lines 200
systemd-analyze --user verify ~/.config/systemd/user/factory-worker.service
```

Or reproduce in the foreground with `factory worker` and read its stderr.
Check that the executable path in the unit exists after upgrades; reinstall
with `factory service install` if it moved.

### Permission denials inside tasks

Factory reports `permission_enforcement` if it cannot set up the sandbox.
During execution, the OS denies prohibited operations. If the executor
handles a denial and exits successfully, validation proceeds. A nonzero
exit after a denial results in an `execution` failure.

- Writes to ordinary files inside or outside the worktree fail with
  "Read-only file system" when `file_write` is not in the `allow` array under
  `[permissions]`. Add `file_write` to the applicable project or global
  configuration; a project section replaces the global section.
- Network access fails when `network` is absent; subprocess creation fails
  with "Operation not permitted" (`fork`/`clone`) when `subprocess` is
  absent. Add only the operations the executor needs.
- Writes to Git metadata (`.git` indirection, worktree Git directories,
  shared refs/objects/config/hooks) and `.factory` configuration are always
  denied regardless of `allow`. Reads of `~/.ssh`, `~/.aws`, `~/.gnupg` and
  `~/.netrc` are always denied. Do not work around these protections;
  configure the executor to avoid them.
- If `FACTORY_SANDBOX=0`, Bubblewrap is missing, namespaces are restricted,
  or seccomp installation fails, the task fails with a sandbox
  initialization diagnostic instead of running unsandboxed. See the
  sections above and [Troubleshooting](troubleshooting.md).

### Missing permissions or dependencies

- Build failures mentioning `dbus` or `pkg-config`: install build-time
  packages from [Ubuntu 24.04 packages](#ubuntu-2404-packages) or
  [Fedora packages](#fedora-packages).
- Runtime failures finding libraries: `ldd "$(command -v factory)"`; ensure
  the distro runtime packages (for example `libdbus-1-3` on Ubuntu/Debian)
  are installed.
- Storage errors: ensure `$FACTORY_HOME` (or `~/.factory/` when unset) is
  writable by your user and not owned by root. Do not run HCF with `sudo`.
- Executor failures: inspect `factory show <TASK>` and `factory logs <TASK>`
  for `executor_startup`, `permission_enforcement` or validation details.

See also the [shared troubleshooting guide](troubleshooting.md) and
[project setup](project-setup.md).
