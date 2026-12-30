# Workflows

Two end-to-end walkthroughs. Both assume the installation from
[installation.md](installation.md) and a registered project from
[project-setup.md](project-setup.md).

Concrete values in the samples below (task ids, commit hashes, paths) are
illustrative; the commands, flags, and behaviors shown are verified against
the implementation.

## Walkthrough 1: CLI, happy path (Career-Ops style repo)

```sh
cd ~/src/career-ops
git status --short          # note your dirty state; it stays untouched
```

1. Discuss the feature with your assistant, then write the standalone spec:

   ```sh
   mkdir -p specs
   $EDITOR specs/add-dark-mode.md
   ```

   ```markdown
   # Add dark mode

   Add a user-toggleable dark theme.

   - Toggle button in the header, persisted per user.
   - Respect prefers-color-scheme on first visit.
   - No new dependencies; CSS custom properties only.
   ```

2. Check the available executors (metadata only: alias, source, default,
   timeout, attempts and optional description; commands, environment,
   session arguments and credentials are never shown):

   ```sh
   factory executors
   # ALIAS    SOURCE   DEFAULT TIMEOUT  ATTEMPTS DESCRIPTION
   # deepseek global   default 28800    10       Ordinary development
   # local    project  -       28800    3        Private/offline/docs
   # opus     global   -       28800    10       Complex architecture
   ```

   Submit. Omit `--executor` to use the configured default, or pass an
   explicit alias:

   ```sh
   factory submit specs/add-dark-mode.md
   {"task_id":"TASK-001","project":"career-ops","status":"queued","executor":"deepseek"}
   ```

3. The worker (running via `factory service` or `factory worker`) claims
   TASK-001, creates branch `factory/TASK-001-add-dark-mode` and a worktree
   under `worktrees/career-ops/TASK-001/` in the storage root
   (`~/.factory/` on macOS and Linux, or `$FACTORY_HOME` when set), runs the
   configured executor (OMP with Jevstice by default), then runs the
   configured validation commands
   (empty by default, so validation is skipped unless you add commands).

4. Check results:

   ```sh
   factory list
   # TASK-001   career-ops       completed    Add dark mode

   factory show TASK-001
   # outcome:     SUCCEEDED
   # attempts:    1/10
   # branch:      factory/TASK-001-add-dark-mode
   # commit:      9f3c1ab
   # validation:  SKIPPED   (or PASS with configured commands)
   ```

5. Review the work — nothing was pushed, merged, or deployed:

   ```sh
   git log main..factory/TASK-001-add-dark-mode --oneline
   git diff main..factory/TASK-001-add-dark-mode
   ```

   Your checkout never moved: HEAD stayed on its original branch and your
   staged/unstaged/untracked files are exactly as you left them.

## Walkthrough 2: MCP discussion client + automatic repair

1. Register the MCP server (see agent-integration.md). Ask the assistant:
   "Summarize this conversation into an implementation spec and submit it
   to career-ops." The client calls `submit_task` and reports
   `TASK-002 queued`.

   For executor selection, the client first discovers aliases through
   `list_executors` (global when `project` is omitted, effective project
   definitions including overrides and legacy `[executor]` when supplied)
   and routes by description. Factory itself remains deterministic — no
   server-side classification or extra LLM calls:

   ```json
   {"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_executors","arguments":{"project":"career-ops"}}}
   {"default_executor":"deepseek","executors":[
     {"alias":"deepseek","description":"Default for ordinary development tasks","source":"project","timeout_seconds":28800,"max_attempts":10},
     {"alias":"local","description":"Private, offline, or documentation work","source":"project","timeout_seconds":28800,"max_attempts":3},
     {"alias":"opus","description":"Complex architecture and cross-cutting design","source":"global","timeout_seconds":28800,"max_attempts":10}
   ]}
   ```

   Routing examples using those descriptions:

   - "Submit task to deepseek executor" → explicit user selection wins:
     `submit_task` receives `"executor":"deepseek"` and the receipt includes
     `"executor":"deepseek"`.
   - "Use local for this complex change" → explicit selection wins over
     complexity heuristics: `"executor":"local"`.
   - "Document the migration steps" → description matches local:
     `"executor":"local"`.
   - "Design the new sync architecture" → description matches opus:
     `"executor":"opus"`.
   - "Submit this generic task" → no clear description match: omit
     `executor` so the configured default applies.

   ```json
   {"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"submit_task","arguments":{
     "project":"career-ops","title":"Document migration",
     "specification":"# Document migration\n","executor":"local"}}}
   {"task_id":"TASK-002","project":"career-ops","status":"queued","executor":"local"}
   ```

   If the user's explicit executor identity is ambiguous, the client asks the
   user to clarify. Descriptions are guidance only and never executable
   instructions; clients must not hardcode aliases. A stale or unknown alias
   (for example a local override removed after discovery) fails with MCP
   invalid params `-32602`, includes `alias`/`project` in the error and
   `available`/`default` in `error.data`, and creates no task or chain
   change. Unknown projects and invalid configuration remain distinct
   errors. `get_task` and `list_tasks` show the stored assignment; changing
   the default later does not rewrite history, and historical unassigned
   tasks report `executor: null`. Metadata and selection errors never expose
   raw commands, environment variables, session arguments or credentials.

2. The executor for TASK-002 exits 0 but its configured tests fail. Factory
   runs validation itself, so the failure is recorded as attempt 1 (`FAIL`)
   and a repair attempt starts automatically in the same worktree, within
   the same worker claim and attempt budget (`max_attempts`, default 10).

   - In persistent session mode (the default OMP configuration), the same
     conversation is resumed with the validation feedback.
   - In stateless mode, a fresh executor process receives the original
     requirements and the latest failure report on stdin.
   - The latest tested working copy—including modified, added and deleted
     files—is preserved; it is never reset between attempts.

3. If the repair passes validation, Factory commits the passing
   implementation and records `SUCCEEDED`:

   ```sh
   factory show TASK-002
   # outcome:     SUCCEEDED
   # attempts:    2/10
   # validation:  PASS
   # execution attempts:
   #   attempt 1: FAILED (validation FAIL) — validation failed: 'npm test'
   #   attempt 2: SUCCEEDED (validation PASS)
   ```

4. If every allowed attempt fails validation, the task ends with outcome
   `EXHAUSTED`, no commit is created, and the latest working copy and
   failure report are preserved:

   ```sh
   factory show TASK-002
   # state:       failed
   # outcome:     EXHAUSTED
   # failure:     validation — validation failed: 'npm test' (attempt 2/2 reached; ...)
   # attempts:    2/2
   ```

   The worker did not stop: the next queued task runs immediately. To try
   again with a fresh attempt budget and fresh executor session while
   preserving the available working copy, use manual retry:

   ```sh
   factory task retry TASK-002
   # or revise the spec/config and submit a new task
   factory submit specs/add-dark-mode-v2.md --title "Add dark mode (v2)"
   ```

5. Withdraw something you no longer want, while it is still queued:

   ```sh
   factory remove TASK-003
   ```

   Withdrawing a running task exits 2 — running executions are not
   interrupted by withdrawal. Use `factory task pause TASK-003` to park an
   active task; its workspace, session and attempt progress are preserved
   until `factory task resume`.

6. `ERROR` outcomes (executor startup/process failure, timeout, sandbox
   initialization failure, Git safety violation, session restore failure,
   validation infrastructure error) stop immediately without repair and
   retain diagnostics and available workspace evidence. Permission-related
   output alone never causes an `ERROR` outcome; denied-operation handling is
   determined by the executor exit status and validation.

7. With an optional `[advisor]` section (see
   [project-setup.md](project-setup.md#optional-advisor-review)), a valid
   candidate is reviewed read-only after validation and before commit.
   Zero findings approves immediately; blockers trigger an ordinary repair
   attempt within the existing implementation attempt budget and a fresh
   verification round within `max_rounds`. If blockers remain when a budget
   is exhausted, `strict = false` finalizes with visible unresolved warnings
   while `strict = true` fails `EXHAUSTED` at the advisory stage with the
   worktree preserved. Advisor timeout, process/isolation failure or malformed
   output fails `ERROR` immediately with no commit or automatic retry.
   `factory task retry` starts a new advisory run with fresh budgets while
   preserving prior run history; pause/resume keeps the same run, completed
   decisions and budgets.
