# Code Factory

From feature discussion to unattended implementation.

Code Factory turns a conversational feature spec — written down as a
Markdown implementation specification — into working code on a dedicated
Git branch, with no interactive session in the loop. You describe what you
want; a background worker claims the task, runs a coding-agent executor in
an isolated Git worktree, validates the result, and commits it. You review
the branch when it is done.

## What it is

- A single Rust binary, `factory`, providing a CLI, a stdio MCP server, and
  a background worker.
- One SQLite inbox (`~/Library/Application Support/factory/factory.db`)
  shared by all three entry points.
- macOS-first: the worker runs as a launchd LaunchAgent.

## What it is not (MVP scope)

- Not a queue for parallel execution — one task runs at a time.
- No remote MCP transport, no auto-push, no auto-PR, no auto-merge.
- No automatic retry: a failed task stays failed with a recorded failure
  stage, and the next queued task still runs. The owner drives the lifecycle
  manually with `factory task pause|resume|retry|discard <task>`.
- No interactive clarification during execution — the specification must be
  standalone.

## Quick start

```sh
# 1. Install (see docs/installation.md)
cargo install --path .

# 2. Register a repository (inside it)
cd ~/src/career-ops
factory init

# 3. Review the generated configuration
$EDITOR .factory/config.toml

# 4. Submit a specification
factory submit specs/add-dark-mode.md --title "Add dark mode"

# 5. Run the worker (foreground while learning; launchd later)
factory worker

# 6. Watch results
factory list
factory show TASK-001
factory logs TASK-001 --follow
```

## Documentation

| Document | Contents |
| --- | --- |
| [docs/installation.md](docs/installation.md) | Prerequisites, install, first run, launchd service |
| [docs/updating.md](docs/updating.md) | Updating the binary and the LaunchAgent |
| [docs/project-setup.md](docs/project-setup.md) | `.factory/config.toml` reference |
| [docs/cli.md](docs/cli.md) | Every CLI command, flags, exit codes |
| [docs/agent-integration.md](docs/agent-integration.md) | MCP server and executor integration |
| [docs/workflows.md](docs/workflows.md) | End-to-end walkthroughs |
| [docs/troubleshooting.md](docs/troubleshooting.md) | 16 common failure scenarios |

## Architecture in one paragraph

Submissions (CLI or MCP `submit_task`) insert a row into the SQLite inbox.
The worker polls the inbox, atomically claims the oldest queued task,
creates a dedicated branch and worktree from the configured local base
branch, runs the configured executor command inside the worktree with the
full specification on stdin and at `$FACTORY_SPEC_PATH`, enforces
permissions through a macOS seatbelt sandbox, independently re-runs the
project's validation commands, and only then creates the implementation
commit. Success records the branch and commit and removes the worktree;
failure records the stage and keeps the workspace for inspection.
