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
| `submit_task` | `project`, `title`, `specification` | Queue a task; returns `{task_id, project, status}` |
| `list_tasks` | `project?` | Inbox with current states and attempt counts |
| `get_task` | `task_id` | Full detail incl. validation, attempts, sessions and events |
| `remove_task` | `task_id` | Withdraw a queued task |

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
- Permissions enforced by the seatbelt sandbox; a non-permitted operation
  fails the task at `permission_enforcement` rather than hanging on a
  prompt. When OS sandbox enforcement is unavailable, restricted execution
  fails with a diagnostic instead of running unsandboxed.
- Every executor prompt starts with mandatory Git ownership rules that take
  precedence over conflicting task instructions: the executor must not
  commit, push, merge, or create branches, and all implementation changes
  must remain uncommitted.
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
  diagnostic operations; `--no-extensions` and `--no-lsp` disable
  automatic discovery). Jevstice verdicts are diagnostic and never replace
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
6. Executor startup/process failure, executor timeout, permission
   violation, Git safety violation, session restore failure, and
   validation infrastructure errors end immediately with `ERROR`; no
   repair starts and no validation runs against an older version.

Attempts run inside one worker claim. Intermediate validation failures do
not mark the task terminally failed or emit terminal failure
notifications.

Executor `stdout` and `stderr` are captured incrementally as raw text in
observed order and persisted to a task-specific log file outside the
worktree, independent of executor completion. Repair attempts append to the
same log. Resolved machine secret values are redacted across chunk
boundaries before persistence, preview storage or display; inspect logs
with `factory logs <task> [--follow]`.

Because executor integration sits behind a trait, the concrete invocation
is replaceable without touching task lifecycle code.

## MVP exclusions

- No remote (HTTP) MCP transport; the client spawns the process.
- No independent AI evaluation of the implementation; validation is the
  project's own configured commands.
- No interactive clarification mid-execution; a standalone specification is
  required.
- No automatic push, pull request creation, or merge.
