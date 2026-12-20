# Humble Code Factory (hcf)

From feature discussion to unattended implementation.

Write a standalone Markdown specification and submit it to hcf. A background
worker runs your coding agent in a separate Git worktree, so you can keep
working in your checkout. When the task succeeds, you get a local branch
to review. You decide when to merge it.

## What it is

Humble Code Factory is a local task runner for coding agents. One Rust
binary, `factory`, provides a CLI, a stdio MCP server, and a macOS worker
that runs in the foreground or as a launchd LaunchAgent.

- **One queue across repositories.** Submit tasks from the CLI or an MCP
  client. Both share a SQLite inbox at `~/Library/Application Support/factory/factory.db`.
- **Your choice of coding agent.** `factory init` configures OMP with Jevstice
  by default. Each project can use any executor that reads instructions from
  stdin, works in the assigned directory, and returns an exit status.
- **Isolated work.** Each task gets its own branch, worktree, session storage,
  and history. The macOS sandbox protects Git metadata and project configuration.
  You can supply credentials from the OS credential store.
- **Independent validation and repair.** hcf runs your configured checks after
  each attempt and sends failures back to the agent for repair. The default
  limit is 10 attempts, including the first. **Validation is skipped by default**
  until you add commands to `.factory/config.toml`.
- **Control while tasks run.** Stream logs and tool activity, pause and resume
  work, or retry a failed task with its changes intact. Optional Telegram
  notifications report task status changes.

## Current limits

- The worker runs one task at a time.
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

## Roadmap

Checked items are available today. Open items describe planned work.

### Core functionality

- [x] Markdown task specifications
- [x] CLI and stdio MCP server
- [x] Persistent SQLite task queue
- [x] Multi-project management
- [x] Background worker and service management
- [x] Isolated Git branches and worktrees
- [x] Automatic implementation commits
- [x] Interrupted task detection
- [ ] Task priorities and dependencies
- [ ] Scheduled and recurring tasks
- [ ] Automatic task decomposition

### Execution

- [x] Configurable executor command per project
- [x] Persistent and stateless executor sessions
- [x] Execution timeouts and attempt limits
- [x] Automatic validation and repair loop
- [x] OMP and Jevstice integration
- [ ] Concurrent task execution with configurable worker limits
- [ ] Parallel LLM requests with per-provider concurrency limits
- [ ] Multiple named executors with per-task selection
- [ ] Executor pipelines for planning, implementation, review, and repair
- [ ] Automatic executor fallback
- [ ] Token and cost budgets
- [ ] Distributed workers and remote execution

### Task lifecycle

- [x] Submit and withdraw queued tasks
- [x] Pause and resume tasks
- [x] Retry failed tasks with preserved working changes
- [x] Discard tasks and clean up associated Git resources
- [x] Task execution history
- [ ] Cancel tasks while preserving execution history
- [ ] Accept a task and merge its branch locally
- [ ] Reject a task with feedback for automatic rework
- [ ] Built-in task diff and change summary
- [ ] Conflict detection and resolution
- [ ] Rollback of accepted changes

### Configuration and security

- [x] Per-project TOML configuration
- [x] Machine-wide configuration for secrets and notifications
- [x] Native OS credential storage
- [x] Automatic secret injection and log redaction
- [x] Configurable executor environment variables
- [x] Execution sandbox and permission controls
- [x] Git metadata protection
- [x] Custom system prompts through executor arguments
- [ ] Global executor and validation defaults with project-level overrides
- [ ] Reusable executor and validation profiles
- [ ] Factory-managed prompt templates
- [ ] Configurable lifecycle hooks
- [ ] Configuration migration and versioning
- [ ] Docker-based execution isolation

### Validation and quality

- [x] Independent validation commands
- [x] Structured validation failure reports
- [x] Automatic runner recognition for configured commands
- [x] Cargo, pytest, Jest, Vitest, and Go test adapters
- [x] Jevstice tools for requirements, planning, and review
- [ ] Automatic validation command discovery
- [ ] Pre-submission specification quality checks
- [ ] Independent AI reviewer executor
- [ ] Configurable human approval gates
- [ ] Test coverage requirements
- [ ] Regression detection against the base branch

### Observability

- [x] Live execution log streaming
- [x] Structured JSON execution events
- [x] Tool invocation and result tracking
- [x] Attempt-specific log filtering
- [x] Validation and lifecycle logs
- [x] MCP log retrieval with pagination
- [ ] Token usage and cost reporting
- [ ] Execution performance analytics
- [ ] Interactive terminal dashboard (TUI)
- [ ] Web dashboard
- [ ] Environment diagnostics (`factory doctor`)

### Integrations

- [x] MCP integration for AI assistants
- [x] Telegram task lifecycle notifications
- [x] Notification delivery retries
- [ ] GitHub issues, pull requests, and review feedback
- [ ] GitLab issues, merge requests, and review feedback
- [ ] CI/CD pipeline monitoring and automatic failure repair
- [ ] Trello task synchronization
- [ ] Confluence specification import and documentation updates
- [ ] Jira and Linear integration
- [ ] Slack and Discord notifications
- [ ] Incoming and outgoing webhooks

### Platform support

- [x] Native macOS execution
- [x] macOS LaunchAgent
- [x] Credential storage backends configured for macOS, Linux, and Windows
- [ ] Full Linux support with systemd
- [ ] Full native Windows support
- [ ] WSL compatibility
- [ ] Cross-platform CI testing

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
