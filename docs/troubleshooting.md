# Troubleshooting

Common failure scenarios, each with the fix.

### 1. `factory: ... is not inside a Git repository` (exit 2)

`factory init` (or `submit` without `--project`) must run inside a Git
work tree. `cd` into the repo or pass `--project <id>`.

### 2. `repository ... is not registered; run factory init here first` (exit 2)

The current repo is a Git repository but not in the factory registry. Run
`factory init` inside it.

### 3. `unknown project 'x'; registered projects: a, b` (exit 2)

`--project` (or MCP `project`) must be the registered project id — the
slug of `project.name`. Check `factory projects`.

### 4. `invalid configuration in .../config.toml: ...` (exit 2)

TOML parse error, unknown key, or empty `project.name`/`executor.command`.
`deny_unknown_fields` catches typos like `[validation] command` (singular).
The same applies to `$FACTORY_HOME/config.toml`: `[worker]`
`max_concurrent_tasks` must be a positive integer (`0`, `-1`, `3.5` and
`"3"` are rejected), and the worker fails to start until it is fixed —
runtime operations (`factory secrets list`, notifications, redaction) keep
working from the same file, because the startup-only `[worker]` value is
ignored outside worker startup.

### 5. Permission configuration errors

An unsupported operation name or malformed `allow` value in either the
project or machine configuration is an invalid-configuration error. The
diagnostic identifies `project` or `global`, the configuration path, and the
offending entry. CLI configuration errors exit 2; a task encountering invalid
permissions fails before executor invocation. There is no silent fallback.

### 6. `local base branch 'main' not found in ...` (task fails at `workspace_creation`)

The configured `project.base_branch` does not exist locally. The factory
never fetches from remotes. Create/rename the branch or point
`base_branch` at the right one.

### 7. Task fails at `executor_startup`

The `[executor] command` could not be launched (missing binary, bad shell
syntax). The failure detail includes the command and OS error. Background
services run with the `PATH` captured at `factory service install` time
(launchd plist on macOS, systemd user unit on Linux) — reinstall after
changing your `PATH` expectations, or use an absolute executor path. See
[troubleshooting on macOS](installation-macos.md#troubleshooting-on-macos)
and
[troubleshooting on Linux](installation-linux.md#troubleshooting-on-linux).

### 8. Task fails at `execution` (exit N)

The executor ran but exited non-zero. Inspect `factory show <TASK>`
(executor output tail) and, if the worktree was retained, run the command
manually inside it. Executor process failures end with outcome `ERROR` and
do not trigger automatic repair.

### 9. Task fails at `permission_enforcement`

`permission_enforcement` indicates a sandbox setup or startup failure. Ensure
`FACTORY_SANDBOX=0` is absent from the worker environment. On macOS, verify
that `/usr/bin/sandbox-exec` is available. On Linux, check the diagnostic
for missing Bubblewrap, restricted namespaces or seccomp initialization
failures. Factory refuses to run restricted executors unsandboxed. Invalid
permission names or malformed lists are configuration errors, not this stage.

Factory does not scan executor output for permission-denial phrases. A
prohibited operation is denied by the OS sandbox, but an executor that
handles the denial and exits 0 proceeds to normal validation. If the
executor exits non-zero after a denied operation, the task fails at
`execution` with the executor exit code. Permission-related text remains in
`factory logs <task>` for diagnosis. To permit an operation, add it to the
`allow` array under `[permissions]` in the applicable project or global
configuration. A project section replaces the global section; an explicit
empty array denies all. For example: `allow = ["network"]`. Harness-specific
tools (such as OMP `--tools`) must also be allowed in `[executor] command`.
Tasks recorded by older versions may still show a historical
`permission_enforcement` failure inferred from output.

### 10. Task fails at `execution_timeout`

Wall-clock limit (`[executor] timeout_seconds`, default 28800) hit; the
whole executor process group was terminated. Raises an `ERROR` outcome with
no repair. Raise the timeout or shrink the task.

### 11. Task fails at `change_verification`

Either the executor exited 0 without producing changes (empty
implementation, so validation is not run), or the executor modified Git
history (HEAD or branch changed). No Factory commit is created. Usually
means the spec was too vague, the agent exited early, or an executor
violated the Git ownership rules.

### 12. Task ends with `EXHAUSTED` at `validation`

Executor succeeded; one or more configured `[validation] commands` failed
(or exited non-zero) on every allowed attempt. Intermediate failures start
automatic repairs in the same working copy; when `max_attempts` is
exhausted the task ends with outcome `EXHAUSTED`, no commit is created, and
the worktree is retained at the path shown as `workspace:`. Inspect
`factory show <TASK>` / `factory history <TASK>` for per-attempt verdicts
and failure reports, then fix the spec/config and resubmit, or use
`factory task retry <TASK>` for a fresh attempt budget and session while
preserving the working copy.

### 12b. Task ends with `ERROR` at `validation`, `session`, or `commit_creation`

`ERROR` at `validation` means no reliable verdict was available: command
startup failure, validation timeout (`[validation] timeout_seconds`, default
3600), unreadable/invalid runner output, or a required test suite that
executed zero tests. `ERROR` at `session` means a configured persistent
session could not be restored and Factory refused to resume an unrelated
conversation. `ERROR` at `commit_creation` means changes passed validation
but Git commit creation failed. These stop without further repair.

### 13. Task fails at `commit_creation`

Changes existed and validation passed, but the commit failed (e.g. Git
identity/hook problem inside the worktree). The factory commits with inline
identity (`user.name=Code Factory`), so hooks are the usual culprit.

### 14. `cannot withdraw task TASK-002 in state running` (exit 2)

Withdrawal only applies to queued tasks; running executions are never
interrupted. Let it finish, or stop the worker (`factory service stop`)
between tasks.

### 15. A task shows outcome `interrupted` after a restart

The worker died (crash, `kill -9`, logout) while the task was
running/validating. On next start the worker marks it failed/interrupted —
it is never silently re-run. Inspect the retained workspace and resubmit.

### 16. Two workers running at once

Safe by design: the claim is a single atomic SQLite update, so a task is
claimed by exactly one worker. Still, run one worker (`factory service` or
one foreground `factory worker`) to keep ordering predictable.

### 17. Task fails at `executor_startup` with a secret diagnostic

A name in `$FACTORY_HOME/config.toml` `[secrets].inject` is missing from
the configured backend, or that backend is unavailable. Run
`factory secrets list` to see which names are `missing` or `unavailable`.
The diagnostic names the secret (or env file problem) but never prints its
value or a raw secret file line.

- **Native backend (default):** values come only from the OS native
  credential store. Run `factory secrets set <NAME>` to register or rotate
  the value. Environment variables and files are never consulted.
  - macOS: unlock the login Keychain (Keychain Access); the LaunchAgent
    worker runs as your user and reads the same Keychain entries.
  - Linux: ensure a Secret Service provider (for example
    `gnome-keyring`) is installed and unlocked, and the user session bus is
    at `unix:path=/run/user/$(id -u)/bus`. See
    [Linux credential troubleshooting](installation-linux.md#credential-errors-and-headless-limitations).
- **Env backend (`backend = "env"`):** each credential resolves from the
  process environment first, then `env_file` (if configured). Check that
  the file exists, is owned by you with owner-only `0600` permissions
  (`chmod 600`), contains plaintext `KEY=VALUE` lines, and defines the
  required name; or export the variable for the worker. `factory secrets
  set`/`remove` are intentionally rejected in env mode (exit 2) because the
  file and process environment are externally managed. Factory never
  modifies the file and never falls back to native storage in env mode.
  Changes apply on the next executor resolution; restart the service after
  changing its process environment or `[worker]` settings.

## Useful one-liners

```sh
factory history TASK-001              # full event timeline + attempt table
factory service logs --lines 200      # worker log tail (journald on Linux)
journalctl --user -u factory-worker.service -n 200 --no-pager   # Linux worker logs
sqlite3 "${FACTORY_HOME:-$HOME/.factory}/factory.db" \
  "SELECT id,state,outcome,attempts_used,max_attempts FROM tasks ORDER BY submitted_at DESC LIMIT 10"
```

Existing installations that moved or kept legacy data manually should see
[Migrating existing installations](installation.md#migrating-existing-installations).
An installed background service keeps the `FACTORY_HOME` recorded at install
time until you run `factory service install` again.
