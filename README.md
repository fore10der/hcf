# Humble Code Factory (HCF)

HCF automates the work of turning a task into a code change. **The goal is a fully automated code factory that works across all your devices, from task intake through merge.**

Today, HCF handles the middle of that workflow. Submit a Markdown specification and a background worker runs your coding agent in a separate Git worktree. HCF runs the checks you configure, sends failures back for repair, and commits the result on a local branch. You can keep working in your own checkout.

HCF runs natively on **macOS** and **Linux** with the same CLI, project configuration and permission semantics.

[Quick start](#quick-start) · [How it works today](#how-it-works-today) · [Task outcomes](#task-outcomes) · [Documentation](#documentation) · [Roadmap](#roadmap)

## From task intake to merge

The two remaining manual steps are getting work into the queue and merging the result. Planned integrations will let a task move through both steps without someone submitting a specification or clicking merge for every change.

| Stage | Available today | Planned |
| --- | --- | --- |
| Task intake | Submit a standalone specification through the CLI or an MCP client. | Automatically queue work from connected issue trackers and project tools. |
| Implementation | Run a project’s chosen coding agent in an isolated worktree on macOS or Linux. | Split complex tasks and distribute work across workers. |
| Validation and review | Run configured commands and retry failed checks within an attempt limit. | Add independent review and use CI failures to trigger repairs. |
| Merge | HCF commits to a local branch. You review and merge it. | Merge eligible changes automatically. Projects can still require human approval where needed. |
| Device support | Run the worker natively on macOS and Linux. | Extend support to Windows and WSL, with remote execution across devices. |

For example, the goal is for a checkout bug filed in an issue tracker to enter the queue automatically. HCF would prepare a patch, run the project’s checks, repair failures, and merge the change once it meets the project’s criteria. The [roadmap](#roadmap) tracks which parts are available.

## Why use HCF?

A coding agent can write a patch and tell you it ran the tests. If you need to verify that claim, you still have to open the checkout, run the right command, and send any failures back to the agent.

HCF gives that job to the worker. The worker runs your project's validation commands independently of the agent's summary. A failed check gives the agent a concrete report to work from. A limit on attempts keeps the worker from retrying indefinitely.

> [!IMPORTANT]
> New projects start with no validation commands. HCF can report `SUCCEEDED` with validation `SKIPPED`. Add checks to `.factory/config.toml` before relying on HCF to catch regressions.

### What happens if the agent changes the wrong button?

Suppose the checkout button should say **Review order** instead of **Continue**. The agent edits a similar button on the cart page. The application still builds.

| What you configure | What happens |
| --- | --- |
| No validation commands | HCF records `SKIPPED`. The wrong change can reach review. |
| A build command | The build passes. It tells you nothing about the checkout label. |
| A UI test that opens checkout and checks the button text | The test finds **Continue**. HCF returns the failure to the agent for another attempt if the budget allows. |

The last case is where HCF saves you a round of supervision. You can review the resulting branch and the validation history together. The checks still need to cover the behavior you care about.

## Platform support

| Capability | macOS | Linux |
| --- | --- | --- |
| Native execution | Yes | Yes |
| Foreground worker (`factory worker`) | Yes | Yes |
| Background manager | launchd LaunchAgent (`com.codefactory.worker`) | systemd user service (`factory-worker.service`) |
| Sandbox | Seatbelt (`/usr/bin/sandbox-exec`) | Bubblewrap + seccomp (mandatory) |
| Credentials | macOS Keychain (default) or env file | Kernel Keyring + Secret Service (default) or env file |
| Git worktrees | Yes | Yes |
| Independent validation and repair | Yes | Yes |
| Persistent and stateless sessions | Yes | Yes |
| Default storage | `~/.factory/` | `~/.factory/` |
| Background worker logs | Files under `~/.factory/logs/` | journald (`journalctl --user -u factory-worker.service`) |

A nonempty `FACTORY_HOME` overrides storage on both platforms and is used directly; otherwise storage resolves to `~/.factory/` on both macOS and Linux. `XDG_DATA_HOME` is not used for Factory storage. Platform implementations are selected automatically at compile time; there are no new CLI flags, configuration keys or runtime backend switches.

### Prerequisites and limitations

- **macOS:** `/usr/bin/sandbox-exec`, `git`, Rust/Cargo to build, and a compatible executor command. See the [macOS installation guide](docs/installation-macos.md).
- **Linux:** `git`, Bubblewrap (`bwrap`), a kernel with seccomp filters and unprivileged user namespaces, the systemd user manager (`systemctl --user`) for background operation, and the Secret Service + kernel keyring for native credentials (or select the optional read-only env-file backend). See the [Linux installation guide](docs/installation-linux.md) for Ubuntu and Fedora commands.
- Secrets use the OS native credential store by default. Set `[secrets] backend = "env"` and optional `env_file` (plaintext `KEY=VALUE`, owned by you with `0600` permissions) to run automatic workers with process-environment/file-only credentials and no native credential access; see [machine-wide secrets](docs/installation.md#machine-wide-secrets).
- Both sandboxes are required. If the platform sandbox or a required capability is unavailable, or `FACTORY_SANDBOX=0`, HCF refuses to start the executor instead of running unsandboxed.
- The worker executes tasks concurrently up to `[worker] max_concurrent_tasks` in `$FACTORY_HOME/config.toml` (default 1: one task at a time across registered repositories). The limit is read once at worker startup and changes apply on restart; an invalid value fails startup, while runtime operations (secret resolution, notifications) keep working from the same file. One slot is held for the whole pipeline — workspace, executor, validation, repairs, finalization — and the limit is independent of the executor's own LLM/provider capacity. On shutdown, unclaimed tasks stay queued and interrupted ones are reconciled at the next start.
- The MCP server uses local stdio. There is no remote MCP transport.
- The worker cannot ask for clarification during execution.
- HCF does not automatically push, open pull requests, merge, or deploy.
- Existing project configuration files do not automatically pick up changes to the `factory init` template. Review them when upgrading.

## How it works today

1. **Submit a task.** Use the CLI or an MCP client. Both write to the same SQLite queue across projects. Include the requirements and acceptance criteria in the specification because the worker cannot ask follow-up questions.
2. **Isolate the work.** The worker claims the oldest queued tasks (up to its concurrency limit) and creates a branch and worktree from the project's configured local base branch. The executor gets a dedicated session directory and a read-only copy of the original specification at `$FACTORY_SPEC_PATH`.
3. **Run the agent.** HCF passes instructions on standard input. Seatbelt on macOS and Bubblewrap + seccomp on Linux enforce project permissions and protect Git metadata and Factory configuration from executor writes. Both sandboxes deny reads of `~/.ssh`, `~/.aws`, `~/.gnupg` and `~/.netrc`.
4. **Validate and repair.** HCF runs the configured checks after each implementation or repair attempt. When validation commands are configured, HCF's prompt tells the executor that HCF owns verification and validation, so the executor focuses on implementation, tests, and review instead of running builds or tests itself. Projects without configured commands retain the executor's existing autonomy. On validation failure, HCF sends a structured report to the executor in the same worktree. The project can reuse the conversation or start a fresh one. The default budget is **10 attempts total**, including the first.
5. **Hand back the branch.** After validation passes or HCF skips it because no commands are configured, HCF handles the implementation commit. You decide whether to merge, push, or open a pull request.

### Why I use OMP, Jevstice, and Jev

I chose [oh-my-pi (OMP)](https://github.com/can1357/oh-my-pi), [Jevstice](https://github.com/veschin/jevstice), and Jev as my defaults for `factory init`. I want the agent to check its decisions against the task while it works, and I want HCF to run the project's tests independently.

| Component | Role in the checkout example |
| --- | --- |
| OMP | Runs the coding agent that locates the button and edits the component. |
| Jevstice | Gives the agent tools to submit requirements and evidence to Jev and records the verdicts. |
| Jev | Evaluates the submitted evidence. It can flag that a cart page diff leaves the checkout requirement unproven. |
| HCF | Runs the configured checkout test and sends a failure back for repair, even if the agent reports success. |

These are my preferred tools. You can choose a different executor per project. It needs to read instructions from standard input, work in the assigned directory, and return an exit status.

The default prompt tells the agent to use Jevstice throughout the task and to continue if Jev is unavailable. **Jev's verdicts are diagnostic.** They can guide an edit, but they do not grant permissions, trigger HCF's repair loop, or authorize a merge.

## Quick start

HCF is a single Rust executable that provides the CLI, the MCP server, and the worker. Install it natively on macOS or Linux:

- **macOS:** follow the [macOS installation guide](docs/installation-macos.md) for Xcode command-line tools, sandbox verification, Keychain setup and LaunchAgent service.
- **Linux:** follow the [Linux installation guide](docs/installation-linux.md) for Ubuntu/Fedora build and runtime packages, Bubblewrap and seccomp verification, credential setup and systemd user service.

```sh
cargo install --path .
```

In the repository where you want the agent to work, register the project and review its generated configuration.

```sh
cd ~/src/career-ops
factory init
$EDITOR .factory/config.toml
```

Check the base branch and executor command. Set `commands` in the existing `[validation]` section. For example, a Rust project might use the following configuration.

```toml
[validation]
commands = ["cargo test"]
```

Use commands that work in your project's worktree. HCF can recognize common test runners for configured commands. It does not discover which tests your project should run. See [project setup](docs/project-setup.md) for the full configuration.

Named executors and machine-wide defaults live in `$FACTORY_HOME/config.toml` (default `~/.factory/config.toml`). A nonempty `FACTORY_HOME` relocates the whole storage root. Define global aliases under `[executors.<alias>]` with an optional `description`, and select a global default with `[execution] default_executor`; projects can reference it with `[project] default_executor` without duplicating the command, override an alias with a project-local `[executors.<alias>]` definition (replaces the whole global definition) or keep using the legacy `[executor]` section. `factory init` writes a project that references an existing global default when one is configured, and otherwise defines `[executors.local]` and sets `default_executor = "local"` under `[project]`.

```sh
factory executors                     # global definitions outside a project
factory executors --project career-ops # effective definitions for one project
factory config migrate --dry-run       # preview optional [executor] -> [executors.legacy] conversion
factory config migrate                 # apply validated conversion with a byte-identical backup
```

Submit an existing specification and start the foreground worker. `--executor` / `-e` selects a configured alias for that task; omitting it uses the shared configured default. The JSON receipt reports the committed executor.

```sh
factory submit specs/add-dark-mode.md --title "Add dark mode"
factory submit specs/add-dark-mode.md -e smart
factory worker
```

In another terminal, use the task ID returned by submission in place of `TASK-001`.

```sh
factory list
factory show TASK-001
factory logs TASK-001 --follow
```

For background operation:

- **macOS:** [LaunchAgent instructions](docs/installation-macos.md#install-the-background-service) (`launchctl`, `com.codefactory.worker` plist, logs under `~/.factory/logs/`).
- **Linux:** [systemd user service instructions](docs/installation-linux.md#install-the-background-service) (`factory service install`, `~/.config/systemd/user/factory-worker.service`, `factory service logs`, `journalctl --user -u factory-worker.service`).

The same `factory service install|start|stop|restart|status|logs` commands work on both platforms and use the platform's native manager exclusively. On Linux, no automatic daemon fallback exists: if the systemd user manager is unavailable, use `factory worker` in the foreground.

See the [installation entry point](docs/installation.md) for shared configuration such as machine-wide secrets and Telegram notifications.

## Task outcomes

| Outcome | Meaning | What to inspect |
| --- | --- | --- |
| `SUCCEEDED` | HCF completed the task. Validation passed or was skipped. | Review the branch and confirm which commands actually ran. |
| `EXHAUSTED` | Validation failed on the last allowed attempt. | Read the last failure report and inspect the preserved changes before retrying. |
| `ERROR` | An execution, sandbox initialization, session, Git safety, or validation infrastructure problem prevented completion. | Check the logs and preserved workspace to diagnose the cause. |

You can pause and resume work. A manual `factory task retry` starts a fresh session and attempt budget while preserving the working copy. Optional Telegram notifications report task status changes.

## Documentation

The `factory` binary provides the CLI, stdio MCP server, and worker. On both macOS and Linux the queue lives at `~/.factory/factory.db`; a nonempty `FACTORY_HOME` overrides the whole storage root.

| Guide | Contents |
| --- | --- |
| [Installation](docs/installation.md) | Platform selection, supported OS, shared configuration, secrets, notifications and manual storage migration |
| [macOS installation](docs/installation-macos.md) | Fresh macOS setup, sandbox verification, Keychain and LaunchAgent |
| [Linux installation](docs/installation-linux.md) | Fresh Ubuntu/Fedora setup, Bubblewrap + seccomp, systemd user service and diagnostics |
| [Updating](docs/updating.md) | Updating the binary and background service |
| [Project setup](docs/project-setup.md) | Project configuration, permissions, validation and executor sessions |
| [CLI](docs/cli.md) | Commands, flags, service management, logs and exit codes |
| [Agent integration](docs/agent-integration.md) | MCP server and executor integration |
| [Workflows](docs/workflows.md) | End-to-end walkthroughs |
| [Troubleshooting](docs/troubleshooting.md) | Common failures and recovery |

## Roadmap

The goal is to let projects automate the entire path from an incoming task to a merged change across all devices. Checked items are available today. Unchecked items describe planned work.

### Core functionality

- [x] Markdown task specifications
- [x] CLI and stdio MCP server
- [x] Persistent SQLite task queue
- [x] Multi-project management
- [x] Background worker and service management
- [x] Isolated Git branches and worktrees
- [x] Automatic implementation commits
- [x] Interrupted task detection
- [ ] Automatic task intake from connected project tools and issue trackers
- [ ] Task priorities and dependencies
- [ ] Scheduled and recurring tasks
- [ ] Automatic task decomposition

### Execution

- [x] Configurable executor command per project
- [x] Persistent and stateless executor sessions
- [x] Execution timeouts and attempt limits
- [x] Automatic validation and repair loop
- [x] OMP and Jevstice integration
- [x] Concurrent task execution with configurable worker limits
- [ ] Parallel LLM requests with per-provider concurrency limits
- [x] Multiple named executors with per-task selection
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
- [ ] Automatic merging when a change meets the project’s merge criteria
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
- [x] Execution sandbox and permission controls (Seatbelt on macOS, Bubblewrap + seccomp on Linux)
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
- [x] Native Linux execution
- [x] Linux systemd user service
- [x] Full Linux support with systemd
- [x] Credential storage backends configured for macOS, Linux, and Windows
- [x] Cross-platform CI testing
- [ ] Support for using HCF across all devices
- [ ] Full native Windows support
- [ ] WSL compatibility
