# Project setup

Each registered repository carries `.factory/config.toml`. `factory init`
writes the default template when the file is absent and never overwrites or
rewrites an existing one. Existing configuration files that omit the newer
fields remain valid and receive compatible defaults.

## Generated defaults

`factory init` writes OMP with Jevstice as the default executor for new
projects when no usable global default exists:

```toml
[project]
name = "career-ops"        # registry key (slugified becomes the project id)
base_branch = "main"       # LOCAL branch task branches are created from
default_executor = "local"

[executors.local]
command = """
omp --print --mode=json \
  --model=local-llm/qfn3.8 \
  --no-extensions \
  -e "$HOME/.omp/jevstice" \
  --no-lsp \
  --append-system-prompt='You must actively use Jevstice throughout implementation. \
  Call jev_* tools directly as native OMP tools with structured arguments. \
  Do not search for them using shell commands or JavaScript enumeration. \
  Before editing, call jev_requirements with an items array containing one \
  {text, source} per requirement, using exact user quotes for source. \
  Only report a tool as unavailable if an actual invocation confirms it, and include the error. \
  Report skipped checks and inconclusive verdicts separately. \
  Before implementing a complex change, call jev_plan_review. \
  When uncertain about a decision, call jev_consult. \
  During substantial implementation, call jev_course_check. \
  Before finishing, call jev_review and jev_acceptance. \
  Investigate actionable findings and correct confirmed defects. \
  Jevstice verdicts are diagnostic. Continue working if checks are unavailable. \
  Never claim verification that was not performed.' \
  --tools=read,write,edit,grep,glob,\
jev_triage,jev_search_relevance,jev_fact_check,\
jev_requirements,jev_plan_review,jev_consult,\
jev_context,jev_course_check,jev_acceptance,\
jev_review,jev_reaim,jev_text_review,\
jev_anti_slop,jev_issue,jev_todo
"""
timeout_seconds = 28800
max_attempts = 10

[executors.local.session]
mode = "persistent"
start_args = '--session-dir="$FACTORY_SESSION_DIR"'
resume_args = '--resume="$FACTORY_SESSION_PATH"'

[validation]
commands = []
timeout_seconds = 3600

[permissions]
allow = ["file_write", "network"]

[logging]
format = "omp-json"
thoughts = true
tools = true
tool_results = true
validation = true
```

Unknown keys are rejected (`deny_unknown_fields`), so typos fail fast. The
example includes local permissions only when no global `[permissions]`
section exists. If a global section is present, including `allow = []`,
`factory init` omits the local section.

## Named executors and global defaults

When `$FACTORY_HOME/config.toml` (default `~/.factory/config.toml`) defines
`[execution] default_executor` and a matching `[executors.<alias>]`,
`factory init` instead writes a project that selects that global executor
with `[project] default_executor` and omits the local executor definition.
Re-running `factory init` never rewrites an existing configuration.

Machine-wide executors live in `$FACTORY_HOME/config.toml` (default
`~/.factory/config.toml`; a nonempty `FACTORY_HOME` overrides the whole
storage root). Projects can share commands or override them locally:

```toml
# $FACTORY_HOME/config.toml  (default ~/.factory/config.toml)
[execution]
default_executor = "smart"

[executors.smart]
description = "Optional description shown by factory executors"
command = "my-agent --model=fast"
timeout_seconds = 3600
max_attempts = 4

[executors.review]
description = "Slower review model"
command = "my-agent --model=review"
```

```toml
# <repository>/.factory/config.toml
[project]
name = "career-ops"
base_branch = "main"
default_executor = "smart"   # optional project default

[executors.smart]            # optional local override of the global alias
description = "Project-local smart"
command = "my-agent --model=local"
```

- `[executors.<alias>]` accepts the same fields as `[executor]`: optional
  `description`, `command`, `timeout_seconds`, `max_attempts`, `env` and
  `session`. `description` is display-only metadata for discovery.
- Whole-definition override: a project-local `[executors.<alias>]` replaces
  the matching global definition completely. Fields are not merged; omitted
  fields inside the local definition take their ordinary defaults.
- `[project] default_executor` selects the project default.
  `[execution] default_executor` selects the machine-wide default. A
  project with neither the project default, a legacy `[executor]`, nor local
  definitions can use the global default without duplicating any command.
- Legacy `[executor]` remains supported and is exposed as the reserved alias
  `legacy`. Inside a project `[executors.legacy]` is equivalent; defining
  both `[executor]` and `[executors.legacy]` is rejected. Global aliases may
  not be named `legacy`.
- Resolution precedence: explicit `--executor`/`-e` alias, then project
  `default_executor`, then legacy `[executor]`, then global
  `default_executor`. Unknown selected aliases fail with the available
  choices instead of falling through.
- Discovery never exposes raw commands, environment variables, session
  arguments or credentials. It reports alias, source (`global` or `project`),
  default marker, timeout, attempts and the optional description.

```sh
factory executors                       # global definitions outside a project
factory executors --project career-ops  # effective project definitions
factory submit feature.md --executor smart
factory submit feature.md -e smart
```

A machine with no global executors still initializes usable projects: the
generated configuration contains the self-contained `[executors.local]` template
shown above.

## Optional Advisor review

Humble Code Factory can run a bounded independent Advisor review after
implementation and validation, before Factory-owned finalization. Review is
disabled unless configured; a project with no Advisor performs no review
rounds and makes zero reviewer invocations.

```toml
# $FACTORY_HOME/config.toml (default ~/.factory/config.toml)
[advisor]
executor = "review"   # an already defined executor alias
max_rounds = 3        # positive integer; default 3
strict = false        # default false
```

```toml
# <repository>/.factory/config.toml
[advisor]
executor = "review"   # optional override of the global alias
max_rounds = 2
strict = true
```

- An absent effective `[advisor]` section or `enabled = false` means
  `SKIPPED`: zero Advisor invocations and no review cost. A project can
  disable an inherited global review with `[advisor] enabled = false`.
- Project Advisor fields override the corresponding global fields and inherit
  omitted fields. Executor aliases keep the existing whole-definition
  resolution: a local `[executors.review]` replaces the complete matching
  global definition.
- A configured alias enables review by default. When enabled,
  `advisor.executor` must name a resolvable alias and `advisor.max_rounds`
  must be greater than zero; invalid settings are rejected instead of
  falling back to the implementation executor. The same alias may be
  selected explicitly for both implementation and review.
- Every review invocation is a fresh read-only process. HCF never reuses
  implementation conversations, persistent session state, or resume
  arguments, even when the reviewer alias has a `[session]` section; a
  persistent alias's start arguments run only against its own fresh isolated
  session directory. The
  existing OS sandbox denies writes to the candidate, the original checkout,
  Git metadata and Factory state; only an isolated per-invocation scratch
  and session directory is writable. Unavailable sandbox enforcement fails
  closed.
- The reviewer receives the original specification, applicable project rules
  (`.factory/config.toml` and `AGENTS.md`/`CLAUDE.md`/`.factory/rules.md` when
  present), the task diff against its starting revision, and validation
  status/results (including an explicit `SKIPPED` when no validation commands
  are configured). Blocking findings are limited to unmet explicit
  requirements/acceptance criteria, demonstrable introduced defects, or
  explicit project-rule violations, with the violated wording/reference,
  evidence, location, consequence and expected behavior. Suggestions never
  block or trigger repairs.
- Discovery runs once per run and assigns stable IDs (`F1`, `F2`, …). After a
  validated repair, verification receives outstanding findings, previous
  decisions, repair context, changes since the prior review and latest
  validation; it must decide every open ID with a reason. Resolved items
  cannot be reopened and new ordinary blockers are rejected. Newly introduced
  critical repair regressions may be recorded only with causal evidence and
  count against the same budgets. Malformed, incomplete or inconsistent
  responses are Advisor errors.

### Outcomes and budgets

Execution attempts (implementation and every repair, regardless of trigger)
and Advisor review rounds are separate budgets. An Advisor invocation never
consumes an execution attempt, and the reviewer alias's `max_attempts` never
extends the implementation budget.

For a valid candidate with Advisor review:

| Outcome | Behavior |
|---|---|
| `APPROVED` | Proceed to normal Factory finalization and `SUCCEEDED` only when commit/finalization succeeds. |
| Blockers with round and execution budget remaining | Persist decisions and send blocking evidence to the normal repair path, validate the repair, then run verification. |
| Blockers exhausted, `strict = false` (default) | Advisory status `EXHAUSTED`. Finalize normally with visible unresolved warnings; report `SUCCEEDED` only if finalization succeeds. Exhaustion cause records whether `round_budget`, `attempt_budget` or `both` prevented repair. |
| Blockers exhausted, `strict = true` | Advisory status `EXHAUSTED`. Fail with task outcome `EXHAUSTED` at the advisory stage; preserve the worktree and evidence for human review, with no commit and no successor release. |
| Timeout, process failure, isolation failure, or invalid response | Advisory status `ERROR`. Stop immediately with task outcome `ERROR`, preserve diagnostics and worktree, and make no commit, fallback approval or automatic retry. |

`factory show TASK-ID` (and `--json`) reports the latest `advisory` status,
reviewer alias, effective strictness, status, used/allowed rounds, duration,
finding counts by disposition, exhaustion cause, error detail, reviewed
candidate identity and unresolved finding IDs with original statement,
requirement criterion, location, last reason and rounds open; JSON also lists
all `advisor_runs` for the task's retry history and distinguishes approval,
completion with advisory warnings, strict exhaustion, execution failure and
skipped review. `factory advisory TASK-ID` (with `--unresolved`, `--round N`,
`--finding ID`, `--run N`, `--json`) reads the persisted Advisor memory for
rounds, decisions, repair instructions and execution summaries, while
`factory history TASK-ID` and `factory logs TASK-ID` with `--role advisor`
or `--role executor` and `--round N` show the same evidence chronologically
with real roles and review rounds. Tasks executed before Advisor records
existed show no invented reviews and are never presented as approval.

Manual `factory task retry` of a failed task starts a fresh advisor run with
fresh budgets and memory (new run identity) while preserving prior run
history and the existing workspace recovery behavior. Pause/resume keeps the
same run, completed evidence, decisions and budgets; an interrupted
invocation is recorded separately and does not publish decisions or consume
a completed round. Advisor decisions are bound to the reviewed candidate
content (including new files); if the candidate changes before finalization,
stale approval or exhaustion is refused and the task fails without a commit.
Secrets resolved for executors are redacted before Advisor records and
diagnostics are persisted or displayed.

### Optional migration from `[executor]` to `[executors.legacy]`

Runtime support for `[executor]` remains; conversion is optional and never
runs automatically. Preview and apply it explicitly for the resolved project:

```sh
factory config migrate --dry-run   # proposed alias, effective default, conflicts; writes nothing
factory config migrate             # validated conversion with byte-identical backup
factory config migrate --project career-ops
```

The conversion rewrites `.factory/config.toml` only:

- `[executor]` becomes `[executors.legacy]`, with nested `[executor.env]`
  and `[executor.session]` becoming `[executors.legacy.env]` and
  `[executors.legacy.session]`. Command content and quoting, timeout,
  attempts, environment and session arguments are preserved, as are named
  executors and unrelated `[project]`, `[validation]`, `[permissions]` and
  `[logging]` settings.
- An explicit `[project] default_executor` is preserved. Without one,
  `default_executor = "legacy"` is added so a global default cannot redirect
  the project.
- Original and proposed files are validated and must resolve equivalently.
  Invalid TOML/settings, unreadable files, `[executor]` +
  `[executors.legacy]` conflicts, and unsafe conversions fail with exit 2
  and a diagnostic that does not echo command or environment values.
- Already converted files and named-executor-only files succeed unchanged:
  no rewrite, no backup.
- Before replacement, a byte-identical backup is created next to the file
  (`config.toml.backup`, then `config.toml.backup.1`, …) without
  overwriting existing backups, and original access permissions are kept.
  Replacement is atomic; concurrent edits are detected and never
  overwritten; backup failure prevents replacement; install failure leaves
  the original active and report the backup path. Recover by copying the
  reported backup back to `.factory/config.toml`.

```toml
# before
[project]
name = "career-ops"
[executor]
command = "my-agent --run"
[executor.env]
PROFILE = "local"

# after
[project]
name = "career-ops"
default_executor = "legacy"
[executors.legacy]
command = "my-agent --run"
[executors.legacy.env]
PROFILE = "local"
```

This is a project TOML cleanup only: it does not move or edit
`$FACTORY_HOME/config.toml`, does not rewrite database task rows, and has no
automatic database migration. Previously assigned `legacy` tasks, pending
historical tasks lacking an alias, paused/retryable tasks and compatible
persistent sessions continue to use the same legacy executor and never
switch to another configured default.

### `[project]`

- `name` — display name; the slugified form is the project id used by
  `--project` and MCP (`career-ops`).
- `base_branch` — the **local** branch used as the workspace base. No fetch
  is performed; the branch must exist locally. Default `main`.
- `default_executor` — optional alias selected when `submit` does not pass
  `--executor`. Falls back to legacy `[executor]`, then global
  `[execution] default_executor`.

### `[executor]`

- `description` — optional human-readable description shown by
  `factory executors`.
- `command` — arbitrary compatible executor command run unattended as
  `/bin/sh -c "<command>"` inside the task worktree. It receives the task
  instructions (initial requirements or repair feedback) on **stdin** and
  the immutable original specification at `$FACTORY_SPEC_PATH`. Other
  environment: `FACTORY_TASK_ID`, `FACTORY_WORKTREE`,
  `FACTORY_PROJECT_NAME`, `FACTORY_BASE_BRANCH`, `FACTORY_ATTEMPT`,
  `FACTORY_MAX_ATTEMPTS`, `CI=1`. No harness-specific arguments are added
  by Factory.
- `timeout_seconds` — wall-clock limit for one executor invocation
  (default 28800). On expiry the whole executor process group is terminated
  and the task ends with outcome `ERROR` at stage `execution_timeout`; no
  repair starts.
- `max_attempts` — total attempts including the initial implementation
  (default 10; must be positive). The first implementation is attempt 1,
  so 10 allows one implementation and up to nine repairs. Passing
  validation on the final allowed attempt still succeeds.
- `[executor.env]` — additional environment variables. Do not put
  credentials here: committed project configuration cannot grant access to
  machine secrets. Machine credentials are allowlisted in
  `$FACTORY_HOME/config.toml` and resolved from the OS native credential
  store by default, or from the process environment plus an optional
  owner-only `0600` plaintext env file when `[secrets] backend = "env"` is
  selected (see `docs/installation.md#machine-wide-secrets`, the platform
  installation guides and `factory secrets`).
- The legacy `[executor]` section is exposed as alias `legacy`. Projects that
  define no legacy section and no `default_executor` resolve the global
  `[execution] default_executor` from `$FACTORY_HOME/config.toml`.

### `[executor.session]`

Optional; when absent (or `mode = "stateless"`) every attempt is a fresh
executor invocation. Both modes preserve the worktree and all uncommitted
changes between attempts.

- `mode = "stateless"` — each attempt receives the original requirements
  (for repairs) and the latest failure report on stdin. No session storage
  is used.
- `mode = "persistent"` — the initial implementation receives `start_args`;
  Factory persists the conversation artifact in a dedicated per-task
  directory exposed as `$FACTORY_SESSION_DIR` and records its path. Repairs
  receive `resume_args` with `$FACTORY_SESSION_PATH` pointing at that exact
  artifact and receive failure feedback on stdin. If the recorded session
  cannot be restored, the task ends with `ERROR` at stage `session`; Factory
  never silently starts an unrelated conversation.
- `start_args` / `resume_args` are shell snippets appended to `command`.
  Any harness-specific flags or resumption mechanism belong here, not in
  the controller. `$FACTORY_SESSION_DIR` and `$FACTORY_SESSION_PATH` are
  also available as environment variables for commands that do not use
  flags.

OMP (`--session-dir`, `--resume`) is one integration for this interface.
Another harness can use different flags or read the environment variables;
the execution controller is unchanged.

### `[validation]`

`commands` run **after every successful implementation or repair attempt**,
inside the same worktree, in order, each via `/bin/sh -c`. Factory runs them
itself — executor-reported success is never trusted.

- `commands = []` (default) — validation is skipped, recorded as
  `SKIPPED`, and a successful implementation is committed. Factory never
  discovers tests automatically.
- `timeout_seconds` — maximum wall-clock time for each validation command
  (default 3600). On expiry the command is terminated and the verdict is
  `ERROR`; no repair starts.
- `runner` — output adapter: `auto` (default), `generic`, `cargo`,
  `pytest`, `jest`, `vitest`, or `gotest`. `auto` recognizes common test
  invocations (`cargo test`, `pytest`, `python -m pytest`, `go test`,
  `jest`, `vitest`); other commands use `generic` semantics (exit status
  only). Known test runners require at least one executed test: a suite
  that executes zero tests is `ERROR`, never inferred as success.

Verdicts:

| Verdict | Meaning | Controller behavior |
| --- | --- | --- |
| `PASS` | Required validation completed successfully | Commit and finish `SUCCEEDED` |
| `FAIL` | Completed validation reported failures | Repair if attempts remain; otherwise `EXHAUSTED` |
| `ERROR` | Reliable verdict unavailable (startup failure, timeout, invalid/unreadable result, zero tests when a suite is required) | Stop immediately with outcome `ERROR` |

Repair prompts include the original requirements, the latest tested working
copy, the latest failure report (failed commands, failed test names,
expected/actual results when available, diagnostics), and the current
attempt number and maximum. The executor is instructed to repair in place
without weakening assertions, skipping tests, or changing acceptance
criteria. Validation configuration is loaded once by Factory and `.factory`
is read-only to the executor.

When `commands` is nonempty, every initial, retry and resumed-session
prompt explicitly states that Code Factory is responsible for executing
validation commands after implementation and instructs the executor not to
run tests, builds, compilation checks, linters or other verification
commands itself. It should treat verification commands as reference
material, implement and update tests, review the changes and exit so
Factory can validate. When the `[validation]` section is missing or
`commands = []`, that validation-ownership guidance is omitted and the
executor retains its existing autonomy.

### `[logging]`

Optional structured task-log capture configuration. Projects without a
`[logging]` section remain valid and use compatible plain-text capture
(`format = "text"`).

- `format` — `text` (default; generic incremental stdout/stderr capture) or
  `omp-json` (consume OMP's line-delimited JSON print-mode event stream).
  Factory never injects or rewrites executor arguments at runtime; for OMP
  JSON capture, `--mode=json` must be present in `[executor] command`.
- `thoughts` — persist explicit executor thinking events (default `false`;
  `factory init` enables it for new OMP projects). Thinking is retrieved
  separately with `factory logs-thoughts`.
- `tools` — persist structured tool invocation events (default `true`).
- `tool_results` — include complete tool results in tool events (default
  `true`; results are never truncated to the `factory show` preview limit).
- `validation` — persist validation start/output/finish events (default
  `true`). Validation commands still run or skip normally regardless of
  logging settings.

Events are stored per task in SQLite with monotonically increasing sequence
numbers, timestamps, attempt numbers, streams and structured payloads.
Memory use is bounded by buffering and the 100 ms / 100-event flush batches;
pending events are flushed before task completion. Resolved machine secrets
are redacted before persistence, display, MCP responses, previews and
diagnostics.

### `[permissions]`

`allow` lists operations the executor may perform. Recognised operations:
`file_write`, `git_read`, `git_commit`, `network`, `subprocess`.

Machine-wide defaults can be set in `$FACTORY_HOME/config.toml` (default
`~/.factory/config.toml`):

```toml
[permissions]
allow = ["file_write", "network"]
```

A project can set its own `.factory/config.toml`:

```toml
[permissions]
allow = ["file_write", "network", "subprocess"]
```

An explicit project `[permissions]` section completely replaces the global
section. The lists are not merged, intersected, or capped by global
permissions; a project may grant additional operations such as `subprocess`,
or grant fewer. If the project section is omitted, the global section is
inherited, including after subsequent global changes are loaded on a new
attempt. If both sections are omitted, every operation is denied.

Omission and an explicit empty list are different: `allow = []` denies all.
For compatibility, a present `[permissions]` table with no `allow` retains
the legacy `file_write`/`network` defaults; omitting the whole table does
not. `factory init` omits the local `[permissions]` template whenever a global
section is present, including `allow = []`, on both executor template paths.
Without a global section, the local template retains `file_write`/`network`.

Unsupported operation names and malformed `allow` lists are configuration
errors. Diagnostics identify the project or global source and the offending
entry; Factory does not silently fall back after a validation failure.

Permission migration is manual and must wait until the updated runtime has
accepted the global configuration. Add the desired global section, verify it,
and only then remove the project override. Do not overwrite conflicting
settings, unrelated settings, or other projects' configuration. The existing
`factory config migrate` command preserves permission-section presence while
converting legacy executor sections; it does not migrate permissions
automatically.

The platform sandbox is selected at compile time and enforces the same
permission semantics on both platforms:

- **macOS:** the executor runs under `/usr/bin/sandbox-exec` (Seatbelt) with
  a profile denying what is not allowed (for example no `network` denies
  `network*`; no `subprocess` denies `process-fork`; no `file_write` denies
  all file writes).
- **Linux:** the executor runs under mandatory Bubblewrap (`bwrap`) with a
  seccomp filter. No `network` uses a separate network namespace; no
  `subprocess` denies process-creating `clone`/`fork`/`vfork`/`clone3`
  calls while allowing the executor to start and use threads; no
  `file_write` binds the filesystem read-only. Bubblewrap, required
  namespaces and seccomp filter installation are probed before startup and
  any failure refuses execution.

With `file_write` enabled, ordinary files inside and outside the worktree,
home configuration, caches, temporary directories and sessions are
writable on both platforms, subject to OS permissions and the protected
paths below. There is no additional worktree-only write restriction.
Harness-specific tool allowlists (such as OMP `--tools`) belong in
`[executor] command`.

Git metadata writes and `.factory` writes are always denied regardless of
`allow`: the worktree `.git` indirection, the worktree-specific Git
directory and the shared repository Git directory (refs, objects, config,
hooks), plus `.factory` in both the worktree and primary repository, are
read-only (including linked worktrees, relative Git metadata paths,
canonical paths, symbolic links and absent `.factory` paths). The executor
may edit working-tree files and run read-only Git commands, but Factory
owns all refs, objects, commits and validation configuration. Reads of
`~/.ssh`, `~/.aws`, `~/.gnupg` and `~/.netrc` are denied on both
platforms regardless of permissions.

The OS sandbox is required. If it is unavailable or initialization fails
(for example missing `/usr/bin/sandbox-exec` on macOS, missing Bubblewrap,
restricted namespaces or seccomp on Linux, or `FACTORY_SANDBOX=0`),
restricted execution fails with a `permission_enforcement` diagnostic
instead of running unsandboxed. Linux prerequisites and diagnostics are in
the [Linux installation guide](installation-linux.md); macOS prerequisites
are in the [macOS installation guide](installation-macos.md).

Factory does not infer runtime permission violations from executor output.
The OS sandbox denies prohibited operations, and permission-related messages
remain in the execution logs. An executor that handles a denial and exits
successfully proceeds to normal validation. Older task records may still
show `permission_enforcement` failures inferred from output.

## Alternative executor example

```toml
[project]
name = "my-project"
base_branch = "main"

[executor]
command = "my-coding-agent --non-interactive"
timeout_seconds = 28800
max_attempts = 10

[executor.session]
mode = "stateless"

[validation]
commands = ["make test"]
timeout_seconds = 3600
runner = "generic"

[permissions]
allow = ["file_write", "network"]

[logging]
format = "text"
```

Factory appends no OMP-specific arguments, requires no Jevstice extension,
and has no dependency on OMP session storage. Existing configurations
without `[logging]` keep working with plain-text stdout/stderr capture.

## Re-registering

`factory init` is idempotent: it updates the registration row and preserves
existing configuration and tasks. A project name collision with a different
repository is rejected.
