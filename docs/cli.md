# CLI reference

Single binary, one command family: `factory <command>`.

## Commands

### `factory init`

Register the Git repository containing the current directory. Writes
`.factory/config.toml` from a template when absent (never overwrites an
existing configuration, so re-running `init` preserves local edits and
existing tasks). Fails with exit 2 outside a Git repository.

When `$FACTORY_HOME/config.toml` (default `~/.factory/config.toml`) defines
`[execution] default_executor` and a matching `[executors.<alias>]`, the new
project references that global alias with `[project] default_executor`
instead of duplicating its command. Without a usable global default, the
template defines `[executors.local]` and sets `default_executor = "local"`
under `[project]`. The template
comments document global executors, project-local overrides, optional
descriptions and legacy `[executor]` support.

If the machine configuration has any `[permissions]` section, including
`allow = []`, `factory init` omits the local permission template on both
executor template paths. Without a global section, it retains the local
`file_write`/`network` template. See `docs/project-setup.md` for replacement,
inheritance, empty-list, validation and migration semantics.

### `factory projects`

List registered projects: id, base branch, repository path.

### `factory submit <file> [--project <id>] [--title <text>] [--executor <alias> | -e <alias>]`

Queue an implementation task from a Markdown specification file.

- `--project` defaults to the registered repository of the current
  directory; pass it explicitly from elsewhere.
- `--title` defaults to the first Markdown heading, else the file stem.
- `--executor` / `-e` selects a configured executor alias for this task.
  Omitted, submission uses the shared configuration default regardless of
  specification content: `[project] default_executor`, then the legacy
  `[executor]` section, then global `[execution] default_executor` in
  `$FACTORY_HOME/config.toml`. An unknown alias exits 2 with the alias and
  available choices and inserts no task; an invalid configured default and
  an unknown project remain distinct actionable errors.

Prints a JSON receipt including the committed executor assignment:

```json
{"task_id":"TASK-001","project":"career-ops","status":"queued","executor":"smart"}
```

### `factory executors [--project <id>]`

List executor aliases and effective metadata without exposing commands,
environment variables, session arguments or credentials.

- Outside a registered project (and without `--project`), lists global
  `[executors.<alias>]` definitions from `$FACTORY_HOME/config.toml`
  (default `~/.factory/config.toml`).
- With `--project <id>`, or inside a registered project, lists the effective
  definitions: global aliases, project-local `[executors.<alias>]`
  whole-definition overrides, and the legacy `[executor]` definition, one
  effective row per alias.
- Each row shows alias, source (`global` or `project`), default marker
  (`default` or `-`), timeout, attempts and the optional description.
- Empty lists print an explicit notice. When no effective default exists,
  no row is marked as default.
- An unknown `--project` exits 2 with the registered project list.

```sh
factory executors
factory executors --project hcf
```

### `factory config migrate [--dry-run] [--project <id>]`

Optionally convert the resolved project's legacy `[executor]` section into
the named `[executors.legacy]` form in `.factory/config.toml`.

- Project resolution matches `factory executors`: `--project <id>` selects a
  registered project explicitly; otherwise the registered repository of the
  current directory is used.
- The command converts `[executor]` to `[executors.legacy]`, including
  `[executor.env]` and `[executor.session]` into
  `[executors.legacy.env]` and `[executors.legacy.session]`. Command text
  and quoting semantics, timeout, attempts, environment, session arguments,
  named executors, and unrelated `[project]`, `[validation]`,
  `[permissions]` and `[logging]` settings are preserved.
- An explicit `[project] default_executor` is kept unchanged. Without one,
  `default_executor = "legacy"` is written so the global
  `[execution] default_executor` cannot redirect this project.
- Original and proposed files are both validated, and effective executor
  resolution must remain equivalent. Invalid TOML or settings, unreadable
  files, conflicting `[executor]` + `[executors.legacy]` definitions, and
  conversions that cannot be proven equivalent fail with exit 2 and an
  actionable diagnostic. Diagnostics never echo command or environment
  values. No replacement template is generated.
- `--dry-run` prints the proposed alias (`legacy`), the effective default,
  conflicts (`none` on a valid plan) and the backup path that would be used.
  It writes no files, creates no backup, and never changes tasks or the
  database.
- A real run creates a byte-identical backup next to the configuration
  (`config.toml.backup`, then `config.toml.backup.1`, … without overwriting
  existing backups), preserves the original file access permissions on the
  backup and replacement, refuses to overwrite a concurrently edited file,
  and installs the validated configuration by atomic replacement in the
  same directory. Backup creation failure prevents replacement; install
  failure leaves the original active and the backup recoverable. The backup
  location is reported. Backups are ordinary files: restore one by copying
  it back to `.factory/config.toml`.
- Files already using `[executors.legacy]` and named-executor-only files are
  successful no-ops: nothing is rewritten and no backup is created.

```sh
factory config migrate --dry-run
factory config migrate
factory config migrate --project career-ops --dry-run
```

Example conversion:

```toml
# before
[project]
name = "career-ops"

[executor]
command = "my-agent --run"
timeout_seconds = 3600
max_attempts = 4
[executor.env]
PROFILE = "local"
[executors.local.session]
mode = "persistent"
resume_args = '--resume="$FACTORY_SESSION_PATH"'
```

```toml
# after
[project]
name = "career-ops"
default_executor = "legacy"

[executors.legacy]
command = "my-agent --run"
timeout_seconds = 3600
max_attempts = 4
[executors.legacy.env]
PROFILE = "local"
[executors.legacy.session]
mode = "persistent"
resume_args = '--resume="$FACTORY_SESSION_PATH"'
```

This is an optional project-file cleanup only. Runtime legacy `[executor]`
support remains, no automatic conversion runs, global configuration is not
moved or edited, and task rows are never rewritten: existing tasks assigned
to `legacy`, pending historical tasks with no alias, paused tasks and
retryable tasks keep resolving the same `legacy` definition and compatible
persistent sessions.

### `factory list [--project <id>] [--json]`

Show the inbox. `--json` emits an array with id, project, title, state,
outcome, submitted_at, executor, attempts_used, max_attempts, depends_on
and follow_ups. The `executor` value is the stored assignment only; a
historical task with no
recorded alias remains `null` and is never attributed to today's default.
Text output includes an `EXECUTOR` column (`-` when unassigned).

### `factory show <task> [--json]`

Full detail: stored executor assignment (`executor`, `-` when unassigned),
specification, state, terminal outcome, direct dependency `depends_on` and
`follow_ups`, attempt count/max, persistent session identifier, timestamps,
failure stage/detail, branch and commit refs, validation verdict/results
(or `SKIPPED`), per-attempt history with individual executor results and
validation verdicts, executor output tail, and workspace path. Historical
tasks with no recorded assignment display no alias and are never resolved
through today's configured default.

Advisor summary detail adds reviewer alias, effective strictness, status,
rounds used/allowed, duration, finding counts by disposition
(`finding_counts.total/open/resolved`), exhaustion cause and the reviewed
candidate identity. Every remaining blocker lists its stable ID, original
statement and requirement criterion, location when recorded, the last
concrete reason and the number of rounds it has stayed open. The
`review_outcome` field distinguishes `approved`, completion with advisory
warnings (`advisory_warnings` for non-strict exhaustion that finalized
successfully), `strict_exhaustion`, `execution_failure` and `skipped`.
JSON also carries `advisory_recorded` and all retained `advisor_runs`.
Tasks with no persisted Advisor records show `advisory: not recorded` and
are never presented as approved.

### `factory remove <task>`

Withdraw a **queued** or **blocked** task. Running tasks are never
interrupted; withdrawing a running or finished task exits 2. Withdrawing a
predecessor does not release its blocked follow-ups.

### `factory task pause <task>`

Pause a **queued**, **running** or **validating** task. A running task's
executor process group is terminated gracefully (SIGTERM, then SIGKILL);
its workspace, branch, commits, uncommitted changes, completed attempt
progress and persistent session identity stay in place. The paused state
is durable: the scheduler skips paused tasks across factory or machine
restarts. Any other state exits 2.

### `factory task resume <task>`

Resume a **paused** task: back to `queued` on the same workspace (the
dirty worktree, attempt progress and applicable persistent session are
preserved; the working copy is never reset). Any other state exits 2.

### `factory task retry <task>`

Retry a **failed** (including `EXHAUSTED` and `ERROR`) task: back to
`queued` on the same branch with a **fresh attempt budget** and **fresh
executor session** (attempts used, session identity, outcome, failure
stage/detail, timestamps, validation and output tail are cleared, and old
session storage is removed). The available working copy is preserved:
workspace recovery reuses the dirty worktree when present, recreates it
from the branch when only the branch remains, or initializes normally when
the failure preceded workspace creation. The first prompt tells the executor
that the previous run stopped and asks it to review any uncommitted changes
and untracked files before editing. For a follow-up, retry requires its
predecessor to have completed successfully or been skipped, and downstream
tasks stay blocked until the retried task succeeds. Any other state exits 2.

### `factory task skip <task>`

Explicitly bypass a **failed** task and release its direct successor while
keeping the failure attempts/events and existing commits. Any other state
exits 2.

### `factory task insert-fix <task> <file> [--title TITLE]`

Insert a corrective task on the same inherited branch immediately before a
**failed** task. The corrective task is executable despite the original
failure; its success does not release the failed task's downstream tasks
until the failed task is retried or skipped.

### `factory task cancel-remaining <task>`

Cancel all pending downstream tasks (`blocked`, `queued`, or `paused`) in the
chain of `<task>`, preserving completed history and any running task.

### `factory task discard <task>`

Discard a task after an interactive `Confirm discard? [y/N]: ` prompt
(only `y`/`yes` confirms; Enter, `n`, Ctrl-C and EOF cancel with exit 0
and no state change). Confirmed discards stop active execution, remove
the task worktree (dirty changes included) and branch, then delete the
task with its events and notifications in one transaction. Tasks in a
dependency chain (having a predecessor or follow-ups) cannot be discarded
because their branch and links are retained for follow-ups. Discard never
sends Telegram notifications.

Recovery transitions are appended to the durable local log
`$FACTORY_HOME/logs/lifecycle.log`. Pause, resume and retry enqueue
Telegram success notifications (subject to the configured event list) and
best-effort `*_failed` alerts; discard logs locally only.

### `factory history <task> [--json]`

Chronological event log (submitted, claimed, workspace_created,
attempt_started, executor_finished, attempt_finished, validation_skipped,
result_*, delivered, …), followed by the per-attempt history table showing
attempt number, attempt outcome, executor result, validation verdict and
error detail, and then the Advisor review chronology.

Each retained Advisor run is shown with a run boundary header (run number,
identity, status/outcome, strictness, reviewer, rounds and duration), followed
by every review invocation in order with mode, associated execution attempt,
round number (and invocation index for repeated attempts at the same round),
verdict or failure/interrupted status, duration, candidate identity and
finding transitions (created, resolved, unresolved). Interrupted and invalid
invocations are shown as such rather than as valid decisions. `--json`
returns the same events, attempts and per-run advisory reports as structured
JSON. Tasks without Advisor records note that no record exists instead of
implying approval.

### `factory advisory <task> [--run N] [--round N] [--finding ID] [--unresolved] [--json]`

Inspect persisted Advisor memory without modifying the task. Default history
lists rounds and findings in order with reviewer, strictness, status, rounds
used/allowed, duration, exhaustion cause, finding counts, candidate identity
and per-round finding transitions.

Optional deterministic filters:

- `--run N` — inspect a prior manual-retry run (defaults to the current or
  latest run). Repeated round numbers and finding IDs are scoped to the
  selected run.
- `--round N` — only the review invocations (including interrupted/error
  attempts) for round `N`, with their historical decisions and transitions.
- `--finding ID` — detailed history for one stable finding ID: original
  violated statement and criterion, expected behavior, evidence, location,
  consequence, each resolution/unresolved evaluation with reason, reviewed
  candidate identity and validation outcome, associated repair instructions
  and execution summary, and final disposition.
- `--unresolved` — remaining blockers in the selected run with their earlier
  evaluations and repair history.
- `--json` — emit the structured report.

Missing explicit records (unknown run, round or finding) exit non-zero with
`this is not an approval`; a legacy task with no Advisor records returns a
clear `recorded: false`/legacy notice.

Non-strict exhaustion that finalized successfully:

```text
$ factory show TASK-042
advisory:    EXHAUSTED — completed with advisory warnings (rounds 3/3, reviewer advisor, non-strict, duration 4s)
advisory findings: 3 total, 1 open, 2 resolved
advisory unresolved blockers:
  F2: Original statement of the unresolved defect (location: work.txt:1) [criterion: Requirement 2]
      open for 3 round(s) since round 1; last reason: still missing the expected guard
```

Strict exhaustion fails the task with `EXHAUSTED` at the advisory stage and
preserves the worktree for inspection:

```text
$ factory show TASK-043
state:       failed
outcome:     EXHAUSTED
failure:     advisory — advisory blockers remain after 3/3 rounds ...
advisory:    EXHAUSTED — strict exhaustion (rounds 3/3, reviewer advisor, strict, duration 3s)
advisory exhaustion: round_budget
advisory unresolved blockers:
  F1: Missing required guard (location: work.txt:1) [criterion: Requirement 1]
      open for 3 round(s) since round 1; last reason: guard still absent in round 3
```

### `factory logs <task> [--follow] [--attempt N] [--role ROLE] [--round N] [--only CATEGORY] [--tail N] [--json]`

Display structured execution logs for a task from SQLite, in observed
chronological order across execution, validation, automatic repairs,
manual retries, pauses/resumes and worker restarts. Each event retains its
timestamp, execution attempt, recorded role (`executor` or `advisor`),
Advisor run and review round where applicable, category, stream and payload.

Options:

- `--follow` — display existing matching history, stream new matching
  events while the task is queued, running or validating, and drain
  remaining events before exiting at a terminal state.
- `--attempt N` — only events associated with execution attempt `N`.
- `--role ROLE` — restrict to `executor` or `advisor`. Agent output and
  tools carry their real role, attempt, run and review round; historical
  rows recorded without role evidence remain unfiltered-visible with a null
  role and are never guessed into a role.
- `--round N` — only events associated with Advisor review round `N`.
- `--only CATEGORY` — restrict to `tools`, `validation`, `messages`,
  `output`, `lifecycle` or `advisory`.
- `--tail N` — only the last `N` matching events.
- `--json` — emit structured JSON events: a JSON array for historical
  retrieval, or one JSON object per line while following.

Structured review lifecycle events are persisted in task sequence order:
`review_started`, `review_finished`, `review_skipped`, `review_failed`,
`finding_created`, `finding_resolved`, `finding_rejected` (continuing
rejection/unresolved decision) and `review_exhausted`. Legacy logs remain
readable with null role/run/round.

Complete event history is retained in SQLite without truncation, rotation
or expiration; `factory show` still keeps the bounded 8,000-byte
`executor_output_tail` preview. Resolved machine-wide secret values are
redacted before events reach SQLite, CLI output, MCP responses, previews
and diagnostics, including secrets split across streaming chunks.

### `factory logs-thoughts <task> [--follow]`

Display explicit thinking events emitted by the executor (for example OMP
JSON `thinking_delta` / completed thinking blocks). Thinking is kept
separate from ordinary `factory logs` output. Supports historical and live
following; tasks or executors without thinking events exit successfully
with a notice. Thinking events use the same SQLite retention and secret
redaction rules. Legacy file-based task logs under `logs/tasks/<task>.log`
are migrated into SQLite idempotently at startup as unstructured generic
legacy output without fabricating timestamps or attempts.

### `factory worker [--poll-seconds <n>]`

Run the background worker in the foreground (default poll 5s). Claims the
oldest queued tasks and executes them end to end, up to
`[worker] max_concurrent_tasks` at the same time
(`$FACTORY_HOME/config.toml`, default 1, positive integers only; the limit
is read once at startup, changes apply on restart, an invalid value fails
startup with exit code 2 while runtime operations like secret resolution
and notifications keep working from the same file). Slots fill in FIFO
order and the limit is shared across all projects; each task keeps its own
branch, worktree and session directory. One slot is held for the whole
pipeline (workspace, executor, validation, repairs, finalization),
independent of the executor's own LLM/provider capacity. Idle polls are a
single DB query. `Ctrl-C` or SIGTERM stops it: no new tasks are claimed,
every active executor process group and its descendants is terminated. A
task that was still queued stays queued; a task interrupted mid-run is
reconciled to `interrupted` by the next worker start. Foreground operation
does not require a service manager (on Linux it works without a systemd
user manager).

### `factory mcp`

Serve the MCP interface over stdio (see agent-integration.md).

### `factory service install|start|stop|restart|status|logs [--lines <n>]`

Manage the background worker with the platform's native service manager.
Platform implementations are selected at compile time; there is no
fallback daemon manager.

- **macOS:** launchd LaunchAgent `com.codefactory.worker` at
  `~/Library/LaunchAgents/com.codefactory.worker.plist` (`launchctl`).
  `factory service logs` tails `logs/worker.log` and `logs/worker.err.log`
  under the resolved Factory home.
- **Linux:** systemd user service `factory-worker.service` at
  `~/.config/systemd/user/factory-worker.service` (or
  `$XDG_CONFIG_HOME/systemd/user/factory-worker.service`) (`systemctl --user`).
  `install` writes the unit, runs `daemon-reload`, enables the unit for
  login startup and restarts it without root; reinstall applies changed
  definitions without duplicate services/workers. `status` reports
  `systemctl --user status`; `logs` runs
  `journalctl --user -u factory-worker.service -n <lines> --no-pager`
  (default 40 lines). Explicit `stop` keeps the worker stopped. If
  `systemctl`, the user manager or user session is unavailable, commands
  return actionable diagnostics suggesting `factory worker`; no
  alternative daemon is launched. See
  [Linux installation](installation-linux.md) and
  [macOS installation](installation-macos.md).

Installed service definitions record the resolved `FACTORY_HOME` (default
`~/.factory/` on both platforms). An existing definition keeps its previously
recorded value until `factory service install` is run again; ordinary startup
does not rewrite it. See
[Migrating existing installations](installation.md#migrating-existing-installations).

### `factory secrets set <NAME>`

In the default `native` backend (`[secrets] backend` omitted or
`backend = "native"`), prompt for a secret value without echo and create or
update it in the OS native credential store (macOS Keychain, Linux kernel
keyring/Secret Service, Windows Credential Manager). The value is never
printed and never written to configuration files. Native mode uses no
environment-variable or file fallback.

In the `env` backend (`backend = "env"`), secrets are externally managed in
the process environment and optional `env_file`. `factory secrets set NAME`
exits 2 with an actionable read-only/externally-managed explanation before
prompting or mutating anything; edit the env file or environment directly.

### `factory secrets list`

List names allowlisted in `$FACTORY_HOME/config.toml` with their
configuration status and availability (`available`, `missing`,
`unavailable`). Values are never displayed. In the `env` backend, names
resolve from the process environment first and then the configured
`env_file` (reported read-only without probing native storage). In native
mode availability comes from the OS credential store.

### `factory secrets remove <NAME>`

In the native backend, delete the named entry from the OS native credential
store. The machine allowlist is left unchanged. In the `env` backend,
`factory secrets remove NAME` exits 2 with an actionable
read-only/externally-managed explanation before any mutation.

### `factory notifications test`

Send a test Telegram message through the machine-wide configuration in
`$FACTORY_HOME/config.toml` without executing a task. Exits 0 and prints the
target chat ID on success; exits nonzero with a token-free diagnostic when
notifications are disabled, credentials are missing, or Telegram rejects
the request. Native mode resolves `telegram-bot-token` from native storage;
env mode resolves `TELEGRAM_BOT_TOKEN` from the process environment first
and then `env_file`.

Telegram settings are machine-wide, opt-in, and disabled by default:

```toml
[notifications.telegram]
enabled = true
chat_id = "123456789"
events = ["running", "completed", "failed", "interrupted", "paused", "resumed", "retried"]
```

Store the bot token with `factory secrets set telegram-bot-token` in native
mode, or provide `TELEGRAM_BOT_TOKEN` in the env-mode process environment or
`env_file` (example file with `API_KEY` and `TELEGRAM_BOT_TOKEN` in the
[installation guide](installation.md#env-backend-optional)). The token is
kept out of TOML, SQLite, logs and executor environments, is not part of the
executor secret injection allowlist, and is never exposed to executors even
via inherited environment. Task transitions insert pending notifications
into a transactional SQLite outbox; the worker's dispatcher delivers them
with bounded retries (5 attempts, exponential backoff, Telegram rate-limit
intervals respected), sanitized errors, and resumes pending deliveries after
a restart. A missing token gives a notification-specific diagnostic without
blocking unrelated executor work.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | success |
| 1 | unexpected/internal error |
| 2 | actionable user error (unknown project/task, bad config, withdrawal or lifecycle action rejected, …) |

## Task states and terminal outcomes

`queued → running → validating → terminal`, with `withdrawn` and `failed`
as alternate results. During automatic repair the task returns from
`validating` to `running` for the next attempt. The stored row rests at
`terminal` after a result is recorded; `list`/`show` display the effective
result state (`completed`, `failed`, `withdrawn`) while `outcome` records
the explicit terminal outcome:

| Outcome | Meaning |
| --- | --- |
| `SUCCEEDED` | Validation passed or was intentionally skipped |
| `EXHAUSTED` | Final allowed attempt failed validation |
| `ERROR` | Execution, session, Git safety or validation could not complete reliably |

Owner lifecycle commands add `paused` (skipped by the scheduler until
`factory task resume`) and the transient `discarding` marker used while a
confirmed discard cleans up Git resources and deletes the row.

## Failure stages

`workspace_creation`, `executor_startup`, `execution`,
`permission_enforcement`, `execution_timeout`, `session`, `validation`,
`change_verification`, `commit_creation`. A terminal failure records `stage`
and `detail`. `permission_enforcement` reports explicit sandbox enforcement or
initialization failures (and remains readable on historical records);
Factory does not infer permission violations from executor output.
Permission-related messages are still retained in `factory logs` as
diagnostic output. Invalid permission names or malformed lists are
configuration errors, not `permission_enforcement`; at the execution request
boundary they are reported as `executor_startup` with the source path. See
`docs/troubleshooting.md` for diagnostics. Intermediate validation failures
during automatic repair are recorded per attempt and do not stop the task or
emit terminal failure notifications. Manual `factory task retry` starts a
fresh attempt budget and session; the worker continues with the next queued
task after any terminal outcome.
