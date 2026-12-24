# Agent integration

Two distinct agent roles touch the factory. Do not confuse them.

## 1. The discussion agent (MCP client)

Your conversational client (Claude Code, Claude Desktop, or any MCP client)
talks to the factory through a **local stdio MCP server** — there is no
HTTP endpoint and no network listener.

Register it by launching `factory mcp`:

```json
{
  "mcpServers": {
    "code-factory": {
      "command": "factory",
      "args": ["mcp"]
    }
  }
}
```

(The exact registration block is client-specific; the one above is the
Claude-style shape — check your client's MCP configuration docs.)

### MCP tools

| Tool | Arguments | Purpose |
| --- | --- | --- |
| `list_projects` | — | Registered repositories |
| `submit_task` | `project`, `title`, `specification`, `follow_up_to?`, `position?` | Queue a standalone task or a follow-up (`append` default, or `next`); returns `{task_id, project, status}` |
| `list_tasks` | `project?` | Inbox with current states, attempt counts, `depends_on` and `follow_ups` |
| `get_task` | `task_id` | Full detail incl. dependencies, validation, attempts, sessions and events |
| `get_task_logs` | `task_id`, `after_seq?`, `attempt?`, `category?`, `limit?`, `include_thinking?` | Structured task logs with sequence pagination, filters and explicit thinking access |
| `remove_task` | `task_id` | Withdraw a queued or blocked task |
| `retry_task` | `task_id` | Retry a failed task on its branch while keeping downstream tasks blocked |
| `insert_fix` | `task_id`, `title`, `specification` | Insert a corrective task on the same branch before a failed task |
| `skip_task` | `task_id` | Explicitly bypass a failed task and release its direct successor |
| `cancel_remaining` | `task_id` | Cancel all pending downstream tasks in the failed task's chain |

Follow-up tasks form one linear execution chain per repository branch.
`follow_up_to` references any task in the chain; pending follow-ups are
blocked until their predecessor completes successfully, then release
automatically. Follow-ups reuse the chain branch from its latest commit and
start in a fresh agent context with preceding task summaries and references.
`append` adds after the current chain tail; `next` inserts immediately after
a running task (or before the pending portion when nothing runs) without
interrupting a running task. Task detail and listings expose direct
dependencies as `depends_on` and `follow_ups`. Failed tasks pause automatic
progression; retry, insert fix, skip, and cancel remaining preserve failure
history and existing commits. A failed task's `skip` or a corrective task's
completion releases further execution only through those explicit recovery
actions.

`get_task_logs` returns `{task_id, events, next_seq, has_more}`. Pass
`next_seq` as `after_seq` to continue incrementally, or page from `0` with
`limit` (default 200, capped at 1000) to retrieve complete histories in
bounded responses. `category` accepts `all`, `tools`, `validation`,
`messages`, `output`, `lifecycle`, or `thinking`. Unfiltered retrieval
includes thinking events by default for complete history; pass
`include_thinking: false` to exclude them or `category: "thinking"` to
retrieve them explicitly. Filters by execution `attempt` are supported.
Payloads are pre-redacted and contain complete tool results.

Typical loop: the client runs its summarization command (for example
`/summarize-feature`) to turn the conversation into a standalone Markdown
spec, then calls `submit_task`. Later it checks `get_task` to report
results — outcome, branch, commit, attempt history, validation reports and
failure stage.

## 2. The executor agent (implementation subprocess)

The executor is whatever `[executor] command` names. Factory is
harness-agnostic: the controller has no hardcoded dependency on OMP,
Jevstice, Claude Code, Codex, OpenCode, Gemini CLI or another harness. The
default `factory init` configuration uses OMP with Jevstice, but any
compatible command can replace it without touching Factory.

### Generic executor contract

- Receive task instructions through **stdin**. The initial attempt receives
  the original requirements; repair attempts receive the original
  requirements and the latest structured validation failure report.
- Operate inside the assigned working directory (the task worktree).
- Return a process exit status.
- Respect Factory's workspace and permission boundaries; leave all changes
  uncommitted.
- Persistent conversations are optional. Configure harness-specific
  arguments/session mechanisms in `[executor.session]`; Factory supplies
  `$FACTORY_SESSION_DIR` and `$FACTORY_SESSION_PATH` and stores an opaque
  session identifier.

### Working environment

- Full prompt on **stdin** and the immutable original specification at
  `$FACTORY_SPEC_PATH`.
- Working directory: the task worktree (dedicated branch from the local
  base branch).
- `CI=1` set; it must not prompt for input. `$FACTORY_ATTEMPT` and
  `$FACTORY_MAX_ATTEMPTS` expose attempt progress.
- Seatbelt (`/usr/bin/sandbox-exec`) on macOS and Bubblewrap + seccomp on
  Linux enforce project permissions. Prohibited operations are
  denied by the OS rather than hanging on a prompt; the executor may handle
  a denial and still exit successfully. Factory does not infer runtime
  permission violations from executor output, and permission-related text
  remains visible in execution logs for diagnostics. When OS sandbox
  enforcement is unavailable or fails to initialize, restricted execution
  fails at `permission_enforcement` with a diagnostic instead of running
  unsandboxed.
- Every executor prompt starts with mandatory Git ownership rules that take
  precedence over conflicting task instructions: the executor must not
  commit, push, merge, or create branches, and all implementation changes
  must remain uncommitted. When `[validation].commands` is nonempty, the
  prompt also tells the executor that Code Factory owns verification and
  validation command execution; the executor implements, updates tests and
  reviews its changes, then exits so Factory can run validation. Projects
  without configured validation commands omit that guidance and retain the
  executor's existing autonomy.
- The sandbox denies filesystem writes to Git metadata (the worktree
  `.git` entry, the worktree-specific Git directory, and the shared
  repository Git directory including refs and objects) and to `.factory`
  configuration, while preserving file edits and read-only Git commands.
- Factory records the worktree HEAD and current branch before every attempt
  and verifies them after execution. Any change stops the task with
  `ERROR` at `change_verification` and Factory creates no implementation
  commit.
- Configurable `[permissions]` defaults allow file writes and network
  access and exclude terminal/shell subprocesses. Harness tool allowlists
  live in `[executor] command` (the generated OMP configuration exposes
  only `read`, `write`, `edit`, `grep`, `glob` and the approved Jevstice
  tools). OMP calls Jevstice directly through its native tool interface.
  The allowlist excludes `eval`. `--no-extensions` and `--no-lsp` disable
  automatic discovery.
  Jevstice verdicts are diagnostic and never replace
  Factory's independent validation.

### Automatic repair lifecycle

1. Attempt 1 runs the initial implementation.
2. Factory verifies Git safety and that changes exist, then runs the
   complete configured validation suite independently.
3. `PASS` commits the implementation and removes the worktree (outcome
   `SUCCEEDED`). Empty validation commands skip validation and record
   `SKIPPED` before committing.
4. `FAIL` starts a repair attempt in the same worktree and attempt budget.
   The working copy—modified, added, and deleted files—is preserved.
   Persistent executors resume the recorded conversation; stateless
   executors receive a fresh invocation with the original requirements and
   the latest failure report.
5. Exhausting `max_attempts` on validation failure ends with `EXHAUSTED`,
   preserving the latest working copy and failure report. No commit is
   created.
6. Executor startup/process failure, executor timeout, sandbox
   initialization failure (`permission_enforcement`), Git safety
   violation, session restore failure, and validation infrastructure errors
   end immediately with `ERROR`; no repair starts and no validation runs
   against an older version. A denied operation handled by the executor
   does not independently fail the task: outcome classification comes from
   the executor exit status and validation.

Attempts run inside one worker claim. Intermediate validation failures do
not mark the task terminally failed or emit terminal failure
notifications.

Executor activity is captured as structured events persisted incrementally
in SQLite (`task_log_events`) with per-task monotonically increasing
sequence numbers, timestamps, execution attempts and payloads:

- `text` logging format: generic stdout/stderr chunks in observed order
  (including repair attempts and manual retries).
- `omp-json` format: line-delimited OMP `--mode=json` events are consumed
  directly from stdout, capturing assistant messages, explicit thinking
  blocks (when `thoughts = true`), complete tool calls/arguments/results,
  tool failures with correlation identifiers, and timing. Streamed deltas
  and completed-message events are deduplicated, and OMP session files are
  never inspected.
- Validation commands stream `validation_started`, incremental
  `validation_output` chunks and `validation_finished` (verdict, exit code,
  duration, diagnostics) associated with the attempt. Empty validation
  configuration still skips validation.
- Attempt and task lifecycle events (`attempt_started`,
  `attempt_finished`, `task_finished`) preserve chronological ordering
  across execution, validation and automatic repairs.

Events are buffered with bounded memory, persisted in ordered batches with
idempotent retries (100 ms or 100-event flushes), and flushed before task
completion. Pending events are surfaced as explicit failures instead of
silently incomplete logs. Resolved machine secret values are redacted
across streaming chunk boundaries and recursively in structured payloads
before persistence, CLI/MCP output, previews or diagnostics; thinking and
tool results follow the same rules. `factory logs` and `factory
logs-thoughts` read SQLite incrementally, and existing `logs/tasks/<task>.log`
files are migrated idempotently as generic legacy output. `factory show`
retains its bounded 8,000-byte preview without limiting retained history.

Because executor integration sits behind a trait, the concrete invocation
is replaceable without touching task lifecycle code.

## MVP exclusions

- No remote (HTTP) MCP transport; the client spawns the process.
- No independent AI evaluation of the implementation; validation is the
  project's own configured commands.
- No interactive clarification mid-execution; a standalone specification is
  required.
- No automatic push, pull request creation, or merge.
