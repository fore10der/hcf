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
| `list_tasks` | `project?` | Inbox with current states |
| `get_task` | `task_id` | Full detail incl. validation and events |
| `remove_task` | `task_id` | Withdraw a queued task |

Typical loop: the client runs its summarization command (for example
`/summarize-feature`) to turn the conversation into a standalone Markdown
spec, then calls `submit_task`. Later it checks `get_task` to report
results — branch, commit, failure stage.

## 2. The executor agent (implementation subprocess)

The executor is whatever `[executor] command` names (for example
`claude -p --dangerously-skip-permissions`). The worker launches it
headless inside the task worktree:

- Full specification on **stdin** and at `$FACTORY_SPEC_PATH`.
- Working directory: the task worktree (dedicated branch from the local
  base branch).
- `CI=1` set; it must not prompt for input.
- Permissions enforced by the seatbelt sandbox; a non-permitted operation
  fails the task at `permission_enforcement` rather than hanging on a
  prompt.
- Every executor prompt starts with mandatory Git ownership rules that take
  precedence over conflicting task instructions: the executor must not
  commit, push, merge, or create branches, and all implementation changes
  must remain uncommitted.
- The sandbox denies filesystem writes to Git metadata (the worktree
  `.git` entry, the worktree-specific Git directory, and the shared
  repository Git directory including refs and objects) while preserving
  file edits and read-only Git commands.
- The factory records the worktree HEAD before execution and fails with
  `Executor modified Git history` if it changes. The executor does **not**
  commit, push, or manage branches — the factory owns the Git lifecycle,
  independently validates changes, and creates the implementation commit.

Executor `stdout` and `stderr` are captured incrementally as raw text in
observed order and persisted to a task-specific log file outside the
worktree, independent of executor completion. Resolved machine secret values
are redacted across chunk boundaries before persistence, preview storage or
display; inspect logs with `factory logs <task> [--follow]`.

Because executor integration sits behind a trait, the concrete invocation
is replaceable without touching task lifecycle code.

## MVP exclusions

- No remote (HTTP) MCP transport; the client spawns the process.
- No independent AI evaluation of the implementation; validation is the
  project's own configured commands.
- No interactive clarification mid-execution; a standalone specification is
  required.
