# Code Factory

From feature discussion to unattended implementation.

Code Factory turns a conversational feature spec — written down as a
Markdown implementation specification — into working code on a dedicated
Git branch, with no interactive session in the loop. You describe what you
want; a background worker claims the task, runs a configured coding-agent
executor in an isolated Git worktree, independently validates the result,
repairs failed validation automatically within an attempt budget, and
commits only the passing implementation. You review the branch when it is
done.

## What it is

- A single Rust binary, `factory`, providing a CLI, a stdio MCP server, and
  a background worker.
- Harness-agnostic: the execution controller depends only on a generic
  executor contract (stdin instructions, working directory, exit status,
  configurable session arguments). OMP with Jevstice is the default
  `factory init` configuration, not a runtime dependency.
- Bounded execute/validate/repair loop: the first implementation is attempt
  1; up to `max_attempts` total attempts (default 10) run inside the same
  worker claim. Independent validation owns the PASS/FAIL/ERROR verdict.
- Dedicated per-task branch, worktree, session storage, attempt budget and
  execution history.
- One SQLite inbox (`~/Library/Application Support/factory/factory.db`)
  shared by all three entry points.
- macOS-first: the worker runs as a launchd LaunchAgent.

## What it is not

- Not a queue for parallel execution — one task runs at a time.
- No remote MCP transport, no auto-push, no auto-PR, no auto-merge.
- No automatic test discovery and no language-specific validation defaults.
- No interactive clarification during execution — the specification must be
  standalone.
- No automatic modification of existing project configuration files.
- Automatic repairs stop at the attempt budget with outcome `EXHAUSTED`;
  manual `factory task retry` starts a fresh budget and session while
  preserving the working copy.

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
| [docs/troubleshooting.md](docs/troubleshooting.md) | Common failure scenarios |

## Architecture in one paragraph

Submissions (CLI or MCP `submit_task`) insert a row into the SQLite inbox.
The worker polls the inbox, atomically claims the oldest queued task,
creates a dedicated branch, worktree and session directory from the
configured local base branch, and runs the configured executor command
inside the worktree with the task instructions on stdin and the immutable
original specification at `$FACTORY_SPEC_PATH`. Permissions are enforced
through a macOS seatbelt sandbox; Git metadata and Factory configuration
are read-only to the executor. Factory independently runs the configured
validation suite after every attempt. A validation failure produces a
structured report and starts a repair attempt in the same working copy
(persistent conversation when configured, fresh invocation otherwise),
up to the attempt limit. Only a passing (or intentionally skipped)
validation leads to the Factory-owned implementation commit. Terminal
outcomes are `SUCCEEDED`, `EXHAUSTED` (final allowed attempt failed
validation) and `ERROR` (execution, session, Git safety or validation
infrastructure could not complete reliably); non-success outcomes preserve
the workspace and diagnostic evidence.
