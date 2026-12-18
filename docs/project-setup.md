# Project setup

Each registered repository carries `.factory/config.toml`. `factory init`
writes a template when the file is absent and never overwrites an existing
one.

## Reference

```toml
[project]
name = "career-ops"        # registry key (slugified becomes the project id)
base_branch = "main"       # LOCAL branch task branches are created from

[executor]
command = "claude -p --dangerously-skip-permissions"
timeout_seconds = 3600
# [executor.env]            # extra environment for the executor only
# PATH_EXTRA = "/opt/homebrew/bin"

[validation]
commands = [
    "npm run typecheck",
    "npm test",
]

[permissions]
allow = ["file_write", "git_read", "git_commit"]
```

Unknown keys are rejected (`deny_unknown_fields`), so typos fail fast.

### `[project]`

- `name` — display name; the slugified form is the project id used by
  `--project` and MCP (`career-ops`).
- `base_branch` — the **local** branch used as the workspace base. No fetch
  is performed; the branch must exist locally. Default `main`.

### `[executor]`

- `command` — run unattended as `/bin/sh -c "<command>"` inside the task
  worktree. The full specification arrives on stdin and at the file named
  by `$FACTORY_SPEC_PATH`. Other environment: `FACTORY_TASK_ID`,
  `FACTORY_WORKTREE`, `FACTORY_PROJECT_NAME`, `FACTORY_BASE_BRANCH`, `CI=1`.
- `timeout_seconds` — wall-clock limit (default 3600). On expiry the whole
  executor process group is terminated and the task fails at stage
  `execution_timeout`.
- `[executor.env]` — additional environment variables. Do not put
  credentials here: committed project configuration cannot grant access to
  machine secrets. Machine credentials are allowlisted in
  `$FACTORY_HOME/config.toml` and stored in the OS native credential store
  (see `docs/installation.md` and `factory secrets`).

### `[validation]`

`commands` run **after** the executor, inside the same worktree, in order,
each via `/bin/sh -c`. The factory runs them itself — executor-reported
success is never trusted. An empty list means "no validation step"
(completed outcome notes this).

### `[permissions]`

`allow` lists operations the executor may perform. Recognised operations:
`file_write`, `git_read`, `git_commit`, `network`, `subprocess`. An
unrecognised name is a configuration error. On macOS the executor runs
under `/usr/bin/sandbox-exec` with a profile denying what is not allowed
(e.g. no `network` → socket operations fail with "Operation not permitted"
instead of prompting). Git metadata writes are always denied regardless of
`allow`: the executor may edit working-tree files and run read-only Git
commands, but the factory owns all refs, objects, and commits. Set
`FACTORY_SANDBOX=0` to disable the sandbox for debugging; HEAD is still
verified before and after execution.

## Re-registering

`factory init` is idempotent: it updates the registration row and preserves
existing configuration and tasks. A project name collision with a different
repository is rejected.
