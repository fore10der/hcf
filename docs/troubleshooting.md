# Troubleshooting

Sixteen common scenarios, each with the fix.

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

### 5. `unsupported operation 'foo'; supported operations: ...` (exit 2)

`[permissions] allow` contains a name outside the recognised set
(`file_write`, `git_read`, `git_commit`, `network`, `subprocess`).

### 6. `local base branch 'main' not found in ...` (task fails at `workspace_creation`)

The configured `project.base_branch` does not exist locally. The factory
never fetches from remotes. Create/rename the branch or point
`base_branch` at the right one.

### 7. Task fails at `executor_startup`

The `[executor] command` could not be launched (missing binary, bad shell
syntax). The failure detail includes the command and OS error. For the
launchd service, remember the PATH launchd sees is the one written into the
plist at `factory service install` time — reinstall after changing your
PATH expectations.

### 8. Task fails at `execution` (exit N)

The executor ran but exited non-zero. Inspect `factory show <TASK>`
(executor output tail) and, if the worktree was retained, run the command
manually inside it.

### 9. Task fails at `permission_enforcement`

The executor attempted an operation outside `[permissions] allow` — the
sandbox denied it ("Operation not permitted"). Add the operation (e.g.
`network`) or change the executor's approach. Debug with
`FACTORY_SANDBOX=1`/`0` around a manual `factory worker`.

### 10. Task fails at `execution_timeout`

Wall-clock limit (`[executor] timeout_seconds`) hit; the whole executor
process group was terminated. Raise the timeout or shrink the task.

### 11. Task fails at `change_verification`

The executor exited 0 but produced no changes (empty implementation). No
commit was created. Usually means the spec was too vague for the model or
the agent exited early.

### 12. Task fails at `validation`

Executor succeeded; one of the configured `[validation] commands` exited
non-zero. `factory show <TASK>` lists each command with PASS/FAIL (exit
codes are in `factory show --json`). The worktree is retained at the path
shown as `workspace:`.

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
the OS native credential store, or the store is unavailable/locked. Run
`factory secrets list` to see which names are `missing` or `unavailable`,
then `factory secrets set <NAME>` to register or rotate the value. Factory
never falls back to environment variables or files; if the native store is
unavailable, unlock or start the OS credential service and retry. The
diagnostic names the secret but never prints its value.

## Useful one-liners

```sh
factory history TASK-001              # full event timeline
factory service logs --lines 200      # worker log tail
sqlite3 ~/Library/Application\ Support/factory/factory.db \
  "SELECT id,state,outcome FROM tasks ORDER BY submitted_at DESC LIMIT 10"
FACTORY_SANDBOX=0 factory worker --poll-seconds 1   # debug without sandbox
```
