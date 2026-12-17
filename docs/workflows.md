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
   under `~/Library/Application Support/factory/worktrees/career-ops/TASK-001/`,
   runs the executor, then `npm run typecheck` and `npm test`.

4. Check results:

   ```sh
   factory list
   # TASK-001   career-ops       completed    Add dark mode

   factory show TASK-001
   # branch:      factory/TASK-001-add-dark-mode
   # commit:      9f3c1ab factory(TASK-001): Add dark mode
   # validation:
   #   [PASS] npm run typecheck
   #   [PASS] npm test
   ```

5. Review the work — nothing was pushed, merged, or deployed:

   ```sh
   git log main..factory/TASK-001-add-dark-mode --oneline
   git diff main..factory/TASK-001-add-dark-mode
   ```

   Your checkout never moved: HEAD stayed on its original branch and your
   staged/unstaged/untracked files are exactly as you left them.

## Walkthrough 2: MCP discussion client + failure inspection

1. Register the MCP server (see agent-integration.md). Ask the assistant:
   "Summarize this conversation into an implementation spec and submit it
   to career-ops." The client calls `submit_task` and reports
   `TASK-002 queued`.

2. The executor for TASK-002 exits 0 but its tests fail. The factory runs
   validation itself, so the task fails:

   ```sh
   factory show TASK-002
   # state:       failed
   # failure:     validation — validation failed: 'npm test' (exit 1)
   # workspace:   ~/Library/Application Support/factory/worktrees/career-ops/TASK-002
   ```

   The worktree (and branch) are **retained** on failure so you can open
   the workspace and see exactly what the executor produced.

3. The worker did not stop: the next queued task runs immediately. There is
   no automatic retry — fix the spec or config, then resubmit:

   ```sh
   factory submit specs/add-dark-mode-v2.md --title "Add dark mode (v2)"
   ```

4. Withdraw something you no longer want, while it is still queued:

   ```sh
   factory remove TASK-003
   ```

   Withdrawing a running task exits 2 — running executions are never
   interrupted in the MVP.
