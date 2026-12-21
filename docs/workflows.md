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

2. Submit:

   ```sh
   factory submit specs/add-dark-mode.md
   {"task_id":"TASK-001","project":"career-ops","status":"queued"}
   ```

3. The worker (running via `factory service` or `factory worker`) claims
   TASK-001, creates branch `factory/TASK-001-add-dark-mode` and a worktree
   under `worktrees/career-ops/TASK-001/` in the platform storage root
   (`~/Library/Application Support/factory/` on macOS,
   `$XDG_DATA_HOME/factory/` or `~/.local/share/factory/` on Linux, or
   `$FACTORY_HOME` when set), runs the configured executor (OMP with
   Jevstice by default), then runs the configured validation commands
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
