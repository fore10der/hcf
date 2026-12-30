use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Parser, Subcommand};

use crate::config::ExecutorCatalog;
use crate::error::{FactoryError, Result};
use crate::executor::CommandExecutor;
use crate::git::Git;
use crate::mcp;
use crate::orchestrator::Orchestrator;
use crate::paths;
use crate::projects::Projects;
use crate::secrets::{self, CredentialStore, MachineConfig, NativeCredentialStore};
use crate::service;
use crate::storage::{display_state, Store};
use crate::worker::Worker;

#[derive(Subcommand)]
pub enum TaskAction {
    /// Pause a queued or running task (stops active execution)
    Pause {
        /// Task identifier, e.g. TASK-042
        task: String,
    },
    /// Resume a paused task on its existing workspace
    Resume {
        /// Task identifier, e.g. TASK-042
        task: String,
    },
    /// Retry a failed task on the same branch
    Retry {
        /// Task identifier, e.g. TASK-042
        task: String,
    },
    /// Discard a task: remove worktree and branch, delete the task
    Discard {
        /// Task identifier, e.g. TASK-042
        task: String,
    },
    /// Skip a failed task and release its direct successor
    Skip {
        /// Task identifier, e.g. TASK-042
        task: String,
    },
    /// Cancel all pending downstream tasks in the chain of a failed task
    CancelRemaining {
        /// Task identifier, e.g. TASK-042
        task: String,
    },
    /// Insert a corrective task on the same branch before a failed task
    InsertFix {
        /// Failed task identifier, e.g. TASK-042
        task: String,
        /// Path to the Markdown specification for the corrective task
        file: PathBuf,
        /// Corrective task title (defaults to the first Markdown heading or file stem)
        #[arg(long)]
        title: Option<String>,
    },
}

#[derive(Parser)]
#[command(
    name = "factory",
    version,
    about = "Code Factory: from feature discussion to unattended implementation"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Register the current Git repository and write .factory/config.toml
    ///
    /// Existing configuration files are preserved. Without .factory/config.toml,
    /// the template references the global default executor from
    /// $FACTORY_HOME/config.toml (default: ~/.factory/config.toml) when one is
    /// configured and defined; otherwise it writes a self-contained local
    /// [executors.local] template and selects "local" as the project default.
    Init,
    /// List registered projects
    Projects,
    /// Submit a Markdown implementation specification
    ///
    /// Without --executor, the task uses the shared configuration default:
    /// [project] default_executor, then legacy [executor], then the global
    /// [execution] default_executor in $FACTORY_HOME/config.toml. Unknown
    /// aliases fail before any task is queued.
    #[command(after_help = "Examples:\n  factory submit feature.md\n  factory submit feature.md --executor smart\n  factory submit feature.md -e smart --title \"Feature\"")]
    Submit {
        /// Path to the Markdown specification file
        file: PathBuf,
        /// Target project (defaults to the registered repository of the current directory)
        #[arg(long)]
        project: Option<String>,
        /// Task title (defaults to the first Markdown heading or file stem)
        #[arg(long)]
        title: Option<String>,
        /// Executor alias (defaults to the configured default executor)
        #[arg(long, short = 'e')]
        executor: Option<String>,
    },
    /// List available executor aliases and effective settings
    ///
    /// Outside a registered project, global [executors.<alias>] definitions
    /// from $FACTORY_HOME/config.toml (default: ~/.factory/config.toml) are
    /// listed. With --project, or inside a registered project, effective
    /// definitions are listed: global aliases, project-local
    /// [executors.<alias>] whole-definition overrides, legacy [executor]
    /// support, and the effective default from [project] default_executor,
    /// legacy [executor], or global [execution] default_executor. Discovery
    /// never exposes commands, environment variables, session arguments or
    /// credentials.
    #[command(after_help = "Examples:\n  factory executors\n  factory executors --project hcf\n  factory submit feature.md --executor smart")]
    Executors {
        /// Project id (defaults to the registered repository of the current directory)
        #[arg(long)]
        project: Option<String>,
    },
    /// Inspect or convert a project's legacy [executor] section to [executors.legacy]
    ///
    /// Operates on .factory/config.toml of the project resolved from the
    /// current repository (or --project). Preview with --dry-run. Runtime
    /// legacy support remains, and tasks, the database and the global
    /// machine configuration are never modified or rewritten.
    #[command(after_help = "Examples:\n  factory config migrate --dry-run\n  factory config migrate\n  factory config migrate --project hcf --dry-run")]
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// List tasks in the inbox
    List {
        /// Filter by project
        #[arg(long)]
        project: Option<String>,
        /// Emit JSON
        #[arg(long)]
        json: bool,
    },
    /// Show full task details including execution history
    Show {
        /// Task identifier, e.g. TASK-042
        task: String,
        /// Emit JSON
        #[arg(long)]
        json: bool,
    },
    /// Withdraw a queued task
    Remove {
        /// Task identifier
        task: String,
    },
    /// Show execution history events, attempts and Advisor review chronology for a task
    History {
        /// Task identifier, e.g. TASK-042
        task: String,
        /// Emit JSON
        #[arg(long)]
        json: bool,
    },
    /// Inspect Advisor rounds, findings and unresolved blockers for a task
    #[command(after_help = "Examples:\n  factory advisory TASK-042\n  factory advisory TASK-042 --unresolved\n  factory advisory TASK-042 --round 2\n  factory advisory TASK-042 --finding F2\n  factory advisory TASK-042 --unresolved --json\n  factory advisory TASK-042 --run 1 --finding F1")]
    Advisory {
        /// Task identifier, e.g. TASK-042
        task: String,
        /// Select a prior manual-retry Advisor run (defaults to the latest run)
        #[arg(long)]
        run: Option<u32>,
        /// Restrict history to one review round
        #[arg(long)]
        round: Option<u32>,
        /// Show detailed history for one stable finding ID
        #[arg(long)]
        finding: Option<String>,
        /// Select remaining blockers in the current or latest run
        #[arg(long)]
        unresolved: bool,
        /// Emit JSON
        #[arg(long)]
        json: bool,
    },
    /// Display collected execution logs for a task
    Logs {
        /// Task identifier, e.g. TASK-042
        task: String,
        /// Stream new output while the task is running
        #[arg(long)]
        follow: bool,
        /// Restrict to one execution attempt
        #[arg(long)]
        attempt: Option<u32>,
        /// Restrict to one execution role: executor or advisor
        #[arg(long)]
        role: Option<String>,
        /// Restrict to one Advisor review round
        #[arg(long)]
        round: Option<u32>,
        /// Restrict to a category: tools, validation, messages, output, lifecycle, advisory
        #[arg(long)]
        only: Option<String>,
        /// Show only the last N matching events
        #[arg(long)]
        tail: Option<usize>,
        /// Emit structured JSON events
        #[arg(long)]
        json: bool,
    },
    /// Display explicit thinking events emitted by the executor
    LogsThoughts {
        /// Task identifier, e.g. TASK-042
        task: String,
        /// Stream new thinking output while the task is running
        #[arg(long)]
        follow: bool,
    },
    /// Run the background worker in the foreground
    Worker {
        /// Polling interval in seconds
        #[arg(long, default_value_t = 5)]
        poll_seconds: u64,
    },
    /// Run the MCP server over stdio
    Mcp,
    /// Manage the task lifecycle: pause, resume, retry, skip, insert-fix, cancel-remaining, discard
    Task {
        #[command(subcommand)]
        action: TaskAction,
    },
    #[cfg_attr(target_os = "macos", doc = "Manage the launchd background service")]
    #[cfg_attr(target_os = "linux", doc = "Manage the systemd user background service")]
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Manage machine-wide secrets in the OS native credential store
    Secrets {
        #[command(subcommand)]
        action: SecretsAction,
    },
    /// Manage outbound notifications
    Notifications {
        #[command(subcommand)]
        action: NotificationsAction,
    },
}

#[derive(Subcommand)]
pub enum ConfigAction {
    /// Convert [executor] and [executor.env]/[executor.session] into [executors.legacy]
    Migrate {
        /// Report the proposed alias, effective default and conflicts without writing or creating backups
        #[arg(long)]
        dry_run: bool,
        /// Project id (defaults to the registered repository of the current directory)
        #[arg(long)]
        project: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum NotificationsAction {
    /// Send a test Telegram message using the configured chat and credentials
    Test,
}

#[derive(Subcommand)]
pub enum SecretsAction {
    /// Store or update a secret in the OS native credential store
    Set {
        /// Environment variable name, e.g. TYPESAFE_API_KEY
        name: String,
    },
    /// List configured secret names and availability without revealing values
    List,
    /// Explicitly exercise the real Linux store in opted-in integration tests.
    #[cfg(all(target_os = "linux", any(test, feature = "factory_test_isolation")))]
    #[command(hide = true)]
    LinuxIntegrationList,
    /// Remove a secret from the OS native credential store
    Remove {
        /// Environment variable name, e.g. TYPESAFE_API_KEY
        name: String,
    },
}

#[derive(Subcommand)]
pub enum ServiceAction {
    #[cfg_attr(target_os = "macos", doc = "Install and start the LaunchAgent")]
    #[cfg_attr(target_os = "linux", doc = "Install and start the systemd user service")]
    Install,
    #[cfg_attr(target_os = "macos", doc = "Start (kickstart) the service")]
    #[cfg_attr(target_os = "linux", doc = "Start the systemd user service")]
    Start,
    #[cfg_attr(target_os = "macos", doc = "Stop (bootout) the service")]
    #[cfg_attr(target_os = "linux", doc = "Stop the systemd user service")]
    Stop,
    /// Restart the service
    Restart,
    #[cfg_attr(target_os = "macos", doc = "Print launchd service status")]
    #[cfg_attr(target_os = "linux", doc = "Show systemd user service status")]
    Status,
    #[cfg_attr(target_os = "macos", doc = "Tail worker logs")]
    #[cfg_attr(target_os = "linux", doc = "Show recent worker journal entries")]
    Logs {
        #[arg(long, default_value_t = 40)]
        lines: usize,
    },
}

pub async fn run(cli: Cli) -> Result<std::process::ExitCode> {
    match cli.command {
        Commands::Init => cmd_init().await,
        Commands::Projects => cmd_projects().await,
        Commands::Submit {
            file,
            project,
            title,
            executor,
        } => cmd_submit(file, project, title, executor).await,
        Commands::Executors { project } => cmd_executors(project).await,
        Commands::Config { action } => match action {
            ConfigAction::Migrate { dry_run, project } => {
                cmd_config_migrate(dry_run, project).await
            }
        },
        Commands::List { project, json } => cmd_list(project, json).await,
        Commands::Show { task, json } => cmd_show(&task, json).await,
        Commands::Remove { task } => cmd_remove(&task).await,
        Commands::History { task, json } => cmd_history(&task, json).await,
        Commands::Advisory {
            task,
            run,
            round,
            finding,
            unresolved,
            json,
        } => cmd_advisory(&task, run, round, finding, unresolved, json).await,
        Commands::Logs {
            task,
            follow,
            attempt,
            role,
            round,
            only,
            tail,
            json,
        } => {
            cmd_logs(
                &task, follow, attempt, role, round, only, tail, json,
            )
            .await
        }
        Commands::LogsThoughts { task, follow } => cmd_logs_thoughts(&task, follow).await,
        Commands::Worker { poll_seconds } => cmd_worker(poll_seconds).await,
        Commands::Mcp => cmd_mcp().await,
        Commands::Task { action } => match action {
            TaskAction::Pause { task } => cmd_task_pause(&task).await,
            TaskAction::Resume { task } => cmd_task_resume(&task).await,
            TaskAction::Retry { task } => cmd_task_retry(&task).await,
            TaskAction::Discard { task } => cmd_task_discard(&task).await,
            TaskAction::Skip { task } => cmd_task_skip(&task).await,
            TaskAction::CancelRemaining { task } => cmd_task_cancel_remaining(&task).await,
            TaskAction::InsertFix { task, file, title } => {
                cmd_task_insert_fix(&task, file, title).await
            }
        },
        Commands::Service { action } => cmd_service(action),
        Commands::Secrets { action } => cmd_secrets(action),
        Commands::Notifications { action } => cmd_notifications(action).await,
    }
}

async fn open_store() -> Result<Store> {
    paths::ensure_storage()?;
    let store = Store::open(&paths::database_path()?).await?;
    match store.migrate_legacy_logs(&paths::task_logs_dir()?).await {
        Ok(0) => {}
        Ok(count) => tracing::info!("migrated {count} legacy task log file(s) into SQLite"),
        Err(e) => tracing::warn!("legacy task log migration failed: {e}"),
    }
    Ok(store)
}

async fn open_store_read_only() -> Result<Store> {
    Store::open_read_only(&paths::database_path()?).await
}

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
}

async fn cmd_init() -> Result<std::process::ExitCode> {
    let cwd = std::env::current_dir()?;
    let store = open_store().await?;
    let projects = Projects::new(&store);
    let (config, created) = projects.init(&cwd).await?;
    println!("registered project '{}' (id: {})", config.project.name, slug::slugify(&config.project.name));
    println!("  repository:  {}", cwd.display());
    println!("  base branch: {}", config.project.base_branch);
    if created {
        println!(
            "  configuration written to {}",
            crate::config::ProjectConfig::config_path(&cwd).display()
        );
        if config.executor.is_some() {
            println!("  review executor.command before submitting tasks");
            println!(
                "  machine-wide executors and defaults belong in $FACTORY_HOME/config.toml (default: ~/.factory/config.toml)"
            );
        } else if let Some(alias) = &config.project.default_executor {
            println!(
                "  default executor '{alias}' resolves from $FACTORY_HOME/config.toml (default: ~/.factory/config.toml)"
            );
            println!(
                "  override per project with [project] default_executor or [executors.<alias>]"
            );
        } else {
            println!("  review executor.command before submitting tasks");
        }
    } else {
        println!("  existing .factory/config.toml preserved");
    }
    Ok(exit_ok())
}

async fn cmd_projects() -> Result<std::process::ExitCode> {
    let store = open_store().await?;
    let projects = store.list_projects().await?;
    if projects.is_empty() {
        println!("no registered projects; run `factory init` inside a Git repository");
        return Ok(exit_ok());
    }
    println!("{:<20} {:<12} {}", "PROJECT", "BASE", "REPOSITORY");
    for p in &projects {
        println!("{:<20} {:<12} {}", p.id, p.base_branch, p.repo_path);
    }
    Ok(exit_ok())
}

async fn cmd_submit(
    file: PathBuf,
    project: Option<String>,
    title: Option<String>,
    executor: Option<String>,
) -> Result<std::process::ExitCode> {
    let cwd = std::env::current_dir()?;
    let specification = std::fs::read_to_string(&file).map_err(|e| {
        FactoryError::user(format!("cannot read specification {}: {e}", file.display()))
    })?;
    let store = open_store().await?;
    let projects = Projects::new(&store);
    let project_id = match &project {
        Some(p) => p.clone(),
        None => projects.resolve_cwd_project(&cwd).await?.id,
    };
    let title = title.unwrap_or_else(|| derive_title(&specification, &file));
    let task = projects
        .submit_with_executor(&project_id, &title, &specification, executor.as_deref())
        .await?;
    println!(
        "{}",
        serde_json::json!({
            "task_id": task.id,
            "project": task.project_id,
            "status": "queued",
            "executor": task.executor_alias,
        })
    );
    Ok(exit_ok())
}

async fn cmd_executors(project: Option<String>) -> Result<std::process::ExitCode> {
    let store = open_store().await?;
    let machine = store.load_machine_config()?;
    let project_record = match project {
        Some(id) => match store.get_project(&id).await? {
            Some(record) => Some(record),
            None => {
                let all = store.list_projects().await?;
                return Err(FactoryError::UnknownProject {
                    name: id,
                    available: all.into_iter().map(|p| p.id).collect(),
                });
            }
        },
        None => {
            let cwd = std::env::current_dir()?;
            let projects = Projects::new(&store);
            projects.resolve_cwd_project(&cwd).await.ok()
        }
    };
    let catalog = match &project_record {
        Some(record) => ExecutorCatalog::for_repo(Path::new(&record.repo_path), &machine)?,
        None => ExecutorCatalog::global(&machine)?,
    };
    let metadata = catalog.metadata();
    if metadata.is_empty() {
        match &project_record {
            Some(record) => println!("no executors configured for project '{}'", record.id),
            None => println!("no global executors configured"),
        }
        return Ok(exit_ok());
    }
    println!(
        "{:<16} {:<8} {:<8} {:<9} {:<8} DESCRIPTION",
        "ALIAS", "SOURCE", "DEFAULT", "TIMEOUT", "ATTEMPTS"
    );
    for entry in &metadata {
        let mut line = format!(
            "{:<16} {:<8} {:<8} {:<9} {:<8}",
            entry.alias,
            entry.source.as_str(),
            if entry.default { "default" } else { "-" },
            entry.timeout_seconds,
            entry.max_attempts
        );
        if let Some(description) = &entry.description {
            let description = description.trim();
            if !description.is_empty() {
                line.push(' ');
                line.push_str(description);
            }
        }
        println!("{}", line.trim_end());
    }
    Ok(exit_ok())
}

async fn cmd_config_migrate(
    dry_run: bool,
    project: Option<String>,
) -> Result<std::process::ExitCode> {
    let store = open_store_read_only().await?;
    let record = match project {
        Some(id) => match store.get_project(&id).await? {
            Some(record) => record,
            None => {
                let all = store.list_projects().await?;
                return Err(FactoryError::UnknownProject {
                    name: id,
                    available: all.into_iter().map(|p| p.id).collect(),
                });
            }
        },
        None => {
            let cwd = std::env::current_dir()?;
            let projects = Projects::new(&store);
            projects.resolve_cwd_project(&cwd).await?
        }
    };
    let machine = store.load_machine_config().map_err(|e| {
        FactoryError::user(format!(
            "invalid machine configuration: {}",
            crate::config_migrate::sanitize_diagnostic(&e.to_string())
        ))
    })?;
    let plan = crate::config_migrate::ConfigMigrationPlan::plan_project(
        Path::new(&record.repo_path),
        &machine,
    )?;
    if let Some(reason) = plan.unchanged_reason() {
        println!(
            "config migration: no changes needed for {}",
            plan.config_path().display()
        );
        println!("action: none");
        println!("reason: {}", reason.as_str());
        println!("proposed alias: {}", plan.proposed_alias().unwrap_or("none"));
        println!(
            "effective default: {}",
            plan.effective_default().unwrap_or("none")
        );
        println!("conflicts: none");
        if dry_run {
            println!("mode: dry-run (no files modified)");
        }
        return Ok(exit_ok());
    }
    if dry_run {
        println!(
            "config migration preview (dry-run): {}",
            plan.config_path().display()
        );
        println!("action: convert [executor] to [executors.legacy]");
        println!("proposed alias: {}", plan.proposed_alias().unwrap_or("legacy"));
        println!(
            "effective default: {}",
            plan.effective_default().unwrap_or("none")
        );
        println!(
            "conflicts: {}",
            if plan.conflicts().is_empty() {
                "none".to_string()
            } else {
                plan.conflicts().join("; ")
            }
        );
        match plan.next_backup_path() {
            Some(path) => println!("backup: would create {}", path.display()),
            None => println!("backup: no unused backup filename available"),
        }
        println!("no files were modified and no backup was created; re-run without --dry-run to apply");
        return Ok(exit_ok());
    }
    let outcome = plan.apply()?;
    println!(
        "migrated configuration: {}",
        outcome.config_path.display()
    );
    println!("action: convert [executor] to [executors.legacy]");
    println!(
        "proposed alias: {}",
        outcome.proposed_alias.as_deref().unwrap_or("legacy")
    );
    println!(
        "effective default: {}",
        outcome.effective_default.as_deref().unwrap_or("none")
    );
    println!("conflicts: none");
    if let Some(backup) = &outcome.backup {
        println!("backup: {}", backup.display());
    }
    Ok(exit_ok())
}

fn derive_title(spec: &str, file: &std::path::Path) -> String {
    for line in spec.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix('#') {
            let heading = rest.trim_start_matches('#').trim();
            if !heading.is_empty() {
                return heading.to_string();
            }
        }
    }
    file.file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "implementation task".to_string())
}

async fn cmd_list(project: Option<String>, json: bool) -> Result<std::process::ExitCode> {
    let store = open_store().await?;
    if let Some(p) = &project {
        if store.get_project(p).await?.is_none() {
            let all = store.list_projects().await?;
            return Err(FactoryError::UnknownProject {
                name: p.clone(),
                available: all.into_iter().map(|x| x.id).collect(),
            });
        }
    }
    let tasks = store.list_tasks(project.as_deref()).await?;
    if json {
        let items: Vec<serde_json::Value> = tasks
            .iter()
            .map(|t| {
                serde_json::json!({
                    "id": t.id, "project": t.project_id, "title": t.title,
                    "state": display_state(t), "outcome": t.outcome,
                    "submitted_at": t.submitted_at,
                    "executor": t.executor_alias,
                    "attempts_used": t.attempts_used,
                    "max_attempts": t.max_attempts,
                    "depends_on": t.depends_on,
                    "follow_ups": t.follow_ups,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&items).unwrap());
        return Ok(exit_ok());
    }
    if tasks.is_empty() {
        println!("inbox is empty");
        return Ok(exit_ok());
    }
    println!(
        "{:<10} {:<16} {:<12} {:<12} {}",
        "TASK", "PROJECT", "EXECUTOR", "STATE", "TITLE"
    );
    for t in &tasks {
        println!(
            "{:<10} {:<16} {:<12} {:<12} {}",
            t.id,
            t.project_id,
            t.executor_alias.as_deref().unwrap_or("-"),
            display_state(t),
            t.title
        );
    }
    Ok(exit_ok())
}

async fn cmd_show(task: &str, json: bool) -> Result<std::process::ExitCode> {
    let store = open_store().await?;
    let t = store
        .get_task(task)
        .await?
        .ok_or_else(|| FactoryError::UnknownTask(task.to_string()))?;
    let events = store.task_events(task).await?;
    let attempts = store.task_attempts(task).await?;
    let advisor_runs = store.advisor_summaries(task).await?;
    let advisory = advisor_runs.last().cloned();
    let validation_report = t
        .validation_json
        .as_ref()
        .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok());
    if json {
        let v = serde_json::json!({
            "id": t.id, "project": t.project_id, "title": t.title,
            "specification": t.specification, "state": display_state(&t),
            "outcome": t.outcome, "submitted_at": t.submitted_at,
            "started_at": t.started_at, "finished_at": t.finished_at,
            "failure_stage": t.failure_stage.map(|s| s.as_str()),
            "failure_detail": t.failure_detail,
            "branch": t.branch, "commit": t.commit,
            "workspace_path": t.workspace_path,
            "attempts_used": t.attempts_used,
            "max_attempts": t.max_attempts,
            "session_id": t.session_id,
            "executor": t.executor_alias,
            "depends_on": t.depends_on,
            "follow_ups": t.follow_ups,
            "validation": t.validation_json.as_ref().and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok()),
            "executor_output_tail": t.executor_output_tail,
            "advisory": &advisory,
            "advisory_recorded": !advisor_runs.is_empty(),
            "advisor_runs": &advisor_runs,
            "attempts": attempts,
            "events": events,
        });
        println!("{}", serde_json::to_string_pretty(&v).unwrap());
        return Ok(exit_ok());
    }
    println!("task:        {}", t.id);
    println!("project:     {}", t.project_id);
    println!("title:       {}", t.title);
    println!("executor:    {}", t.executor_alias.as_deref().unwrap_or("-"));
    println!("state:       {}", display_state(&t));
    if let Some(o) = &t.outcome {
        println!("outcome:     {o}");
    }
    if let Some(dep) = &t.depends_on {
        println!("depends on:  {dep}");
    }
    if !t.follow_ups.is_empty() {
        println!("follow-ups:  {}", t.follow_ups.join(", "));
    }
    if let Some(max) = t.max_attempts {
        println!("attempts:    {}/{}", t.attempts_used, max);
    } else if t.attempts_used > 0 {
        println!("attempts:    {}", t.attempts_used);
    }
    if let Some(session) = &t.session_id {
        println!("session:     {session}");
    }
    println!("submitted:   {}", t.submitted_at);
    if let Some(s) = &t.started_at {
        println!("started:     {s}");
    }
    if let Some(f) = &t.finished_at {
        println!("finished:    {f}");
    }
    if let (Some(stage), Some(detail)) = (t.failure_stage, &t.failure_detail) {
        println!("failure:     {} — {}", stage.as_str(), detail);
    }
    if let Some(b) = &t.branch {
        println!("branch:      {b}");
    }
    if let Some(c) = &t.commit {
        println!("commit:      {c}");
    }
    if let Some(w) = &t.workspace_path {
        println!("workspace:   {w}");
    }
    if let Some(parsed) = &validation_report {
        let skipped = parsed
            .get("skipped")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if skipped {
            println!("validation:  SKIPPED");
        } else {
            let verdict = parsed
                .get("verdict")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            println!("validation:  {verdict}");
            if let Some(results) = parsed.get("results").and_then(|r| r.as_array()) {
                for r in results {
                    let cmd = r.get("command").and_then(|c| c.as_str()).unwrap_or("?");
                    let verdict = r
                        .get("verdict")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            if r.get("passed").and_then(|p| p.as_bool()).unwrap_or(false) {
                                "PASS".to_string()
                            } else {
                                "FAIL".to_string()
                            }
                        });
                    println!("  [{verdict}] {cmd}");
                }
            }
        }
    }
    if !attempts.is_empty() {
        println!("execution attempts:");
        for a in &attempts {
            let verdict = a.validation_verdict.as_deref().unwrap_or("-");
            let detail = a
                .error_detail
                .as_deref()
                .map(|d| format!(" — {d}"))
                .unwrap_or_default();
            println!(
                "  attempt {}: {} (validation {verdict}){detail}",
                a.attempt_number, a.outcome
            );
        }
    }
    if advisor_runs.is_empty() {
        println!("advisory:    not recorded (no Advisor review history; not an approval)");
    } else if let Some(summary) = &advisory {
        let reviewer = summary.reviewer.as_deref().unwrap_or("-");
        let strict = if summary.strict { "strict" } else { "non-strict" };
        let duration = summary
            .duration_seconds
            .map(|seconds| format!("{seconds}s"))
            .unwrap_or_else(|| "unknown".to_string());
        println!(
            "advisory:    {} — {} (rounds {}/{}, reviewer {reviewer}, {strict}, duration {duration})",
            summary.status,
            advisory_outcome_label(&summary.review_outcome),
            summary.used_rounds,
            summary.allowed_rounds
        );
        println!(
            "advisory findings: {} total, {} open, {} resolved",
            summary.finding_counts.total,
            summary.finding_counts.open,
            summary.finding_counts.resolved
        );
        if let Some(candidate) = &summary.candidate_identity {
            println!("advisory candidate: {candidate}");
        }
        if let Some(cause) = &summary.exhaustion_cause {
            println!("advisory exhaustion: {cause}");
        }
        if let Some(detail) = &summary.error_detail {
            println!("advisory error: {detail}");
        }
        if !summary.unresolved.is_empty() {
            println!("advisory unresolved blockers:");
            for warning in &summary.unresolved {
                let location = warning
                    .location
                    .as_deref()
                    .map(|location| format!(" (location: {location})"))
                    .unwrap_or_default();
                println!(
                    "  {}: {}{} [criterion: {}]",
                    warning.id, warning.statement, location, warning.requirement
                );
                println!(
                    "      open for {} round(s) since round {}; last reason: {}",
                    warning.open_rounds, warning.discovered_round, warning.reason
                );
            }
        }
    }
    if let Some(tail) = &t.executor_output_tail {
        println!("executor output (tail):");
        for line in tail.lines() {
            println!("  {line}");
        }
    }
    println!("specification:");
    for line in t.specification.lines() {
        println!("  {line}");
    }
    Ok(exit_ok())
}

async fn cmd_logs(
    task: &str,
    follow: bool,
    attempt: Option<u32>,
    role: Option<String>,
    round: Option<u32>,
    only: Option<String>,
    tail: Option<usize>,
    json: bool,
) -> Result<std::process::ExitCode> {
    let store = open_store().await?;
    let t = store
        .get_task(task)
        .await?
        .ok_or_else(|| FactoryError::UnknownTask(task.to_string()))?;
    let role = match role.as_deref() {
        Some(value) => Some(crate::log_event::LogRole::parse(value).ok_or_else(|| {
            FactoryError::user(format!(
                "unknown log role '{value}'; expected executor or advisor"
            ))
        })?),
        None => None,
    };
    let kinds = match only.as_deref() {
        Some(category) => {
            let normalized = category.trim().to_ascii_lowercase();
            if matches!(normalized.as_str(), "thinking" | "thoughts") {
                return Err(FactoryError::user(
                    "thinking logs are available through `factory logs-thoughts`",
                ));
            }
            crate::log_event::kinds_for_category(category, false)?
        }
        None => Some(crate::log_event::LogKind::ordinary_kinds()),
    };
    let query = crate::log_event::LogQuery {
        after_seq: 0,
        attempt,
        role,
        round,
        kinds,
        tail,
        limit: None,
    };
    stream_task_logs(
        &store,
        &t.id,
        follow,
        query,
        json,
        if json {
            None
        } else {
            Some(format!("no execution logs for {}", t.id))
        },
    )
    .await?;
    Ok(exit_ok())
}

async fn cmd_logs_thoughts(task: &str, follow: bool) -> Result<std::process::ExitCode> {
    let store = open_store().await?;
    let t = store
        .get_task(task)
        .await?
        .ok_or_else(|| FactoryError::UnknownTask(task.to_string()))?;
    let query = crate::log_event::LogQuery {
        after_seq: 0,
        attempt: None,
        role: None,
        round: None,
        kinds: Some(vec![crate::log_event::LogKind::AgentThinking]),
        tail: None,
        limit: None,
    };
    stream_task_logs(
        &store,
        &t.id,
        follow,
        query,
        false,
        Some(format!("no thinking logs for {}", t.id)),
    )
    .await?;
    Ok(exit_ok())
}

async fn stream_task_logs(
    store: &Store,
    task_id: &str,
    follow: bool,
    mut query: crate::log_event::LogQuery,
    json: bool,
    empty_message: Option<String>,
) -> Result<usize> {
    let mut displayed = 0usize;
    let mut cursor = 0i64;
    let initial = store.query_task_logs(task_id, &query).await?;
    if !follow {
        if json {
            let text = serde_json::to_string_pretty(&initial)
                .map_err(|e| FactoryError::user(format!("cannot serialize log events: {e}")))?;
            println!("{text}");
            return Ok(initial.len());
        }
        if initial.is_empty() {
            if let Some(message) = empty_message {
                eprintln!("{message}");
            }
            return Ok(0);
        }
        emit_log_events(&initial, false)?;
        return Ok(initial.len());
    }
    emit_log_events(&initial, json)?;
    displayed += initial.len();
    if let Some(last) = initial.last() {
        cursor = last.seq;
    }
    query.tail = None;
    loop {
        let active = match store.get_task(task_id).await? {
            Some(current) => matches!(
                current.state,
                crate::task::TaskState::Queued
                    | crate::task::TaskState::Running
                    | crate::task::TaskState::Validating
            ),
            None => false,
        };
        if !active {
            // Drain events persisted between the last poll and the terminal state.
            loop {
                query.after_seq = cursor;
                let events = store.query_task_logs(task_id, &query).await?;
                if events.is_empty() {
                    break;
                }
                emit_log_events(&events, json)?;
                displayed += events.len();
                cursor = events.last().map(|e| e.seq).unwrap_or(cursor);
            }
            if displayed == 0 {
                if let Some(message) = empty_message {
                    eprintln!("{message}");
                }
            }
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        query.after_seq = cursor;
        let events = store.query_task_logs(task_id, &query).await?;
        if !events.is_empty() {
            emit_log_events(&events, json)?;
            displayed += events.len();
            cursor = events.last().map(|e| e.seq).unwrap_or(cursor);
        }
    }
    Ok(displayed)
}

fn emit_log_events(events: &[crate::log_event::LogEvent], json: bool) -> Result<()> {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    if json {
        for event in events {
            let line = serde_json::to_string(event)
                .map_err(|e| FactoryError::user(format!("cannot serialize log event: {e}")))?;
            writeln!(out, "{line}")?;
        }
        out.flush()?;
        return Ok(());
    }
    // Merge consecutive streaming chunks of the same category/attempt/stream
    // so a single assistant/thinking/output message reads coherently while
    // preserving event categories and timestamps in the group header.
    let mut groups: Vec<(&crate::log_event::LogEvent, String)> = Vec::new();
    for event in events {
        let body = format_log_payload(event.kind, &event.payload);
        if is_streaming_chunk_kind(event.kind) {
            if let Some((last, combined)) = groups.last_mut() {
                if last.kind == event.kind
                    && last.attempt == event.attempt
                    && last.role == event.role
                    && last.run == event.run
                    && last.round == event.round
                    && last.stream == event.stream
                {
                    combined.push_str(&body);
                    continue;
                }
            }
        }
        groups.push((event, body));
    }
    for (event, body) in groups {
        writeln!(out, "{}", format_log_event_body(event, &body))?;
    }
    out.flush()?;
    Ok(())
}

fn is_streaming_chunk_kind(kind: crate::log_event::LogKind) -> bool {
    use crate::log_event::LogKind;
    matches!(
        kind,
        LogKind::AgentMessage
            | LogKind::AgentThinking
            | LogKind::GenericOutput
            | LogKind::ValidationOutput
    )
}

fn format_log_event_body(event: &crate::log_event::LogEvent, body: &str) -> String {
    let mut line = String::new();
    line.push_str(event.timestamp.as_deref().unwrap_or("-"));
    line.push_str(" [");
    line.push_str(event.kind.as_str());
    line.push(']');
    if let Some(attempt) = event.attempt {
        line.push_str(&format!(" attempt={attempt}"));
    }
    if let Some(role) = event.role {
        line.push_str(&format!(" role={}", role.as_str()));
    }
    if let Some(run) = event.run {
        line.push_str(&format!(" run={run}"));
    }
    if let Some(round) = event.round {
        line.push_str(&format!(" round={round}"));
    }
    if let Some(stream) = &event.stream {
        line.push_str(&format!(" stream={stream}"));
    }
    if !body.is_empty() {
        line.push(' ');
        line.push_str(body);
    }
    line
}

fn format_log_payload(
    kind: crate::log_event::LogKind,
    payload: &serde_json::Value,
) -> String {
    use crate::log_event::LogKind;
    let get = |key: &str| payload.get(key);
    let json_value = |value: Option<&serde_json::Value>| match value {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
        None => String::new(),
    };
    match kind {
        LogKind::AgentMessage
        | LogKind::AgentThinking
        | LogKind::GenericOutput
        | LogKind::ValidationOutput => crate::log_event::payload_text(payload)
            .map(str::to_string)
            .unwrap_or_else(|| json_value(Some(payload))),
        LogKind::AttemptStarted => format!(
            "attempt {}/{}",
            json_value(get("attempt")),
            json_value(get("max_attempts"))
        ),
        LogKind::ToolStarted => {
            let mut parts = vec![format!("tool={}", json_value(get("tool")))];
            if let Some(id) = get("tool_call_id") {
                parts.push(format!("tool_call_id={}", json_value(Some(id))));
            }
            parts.push(format!("arguments={}", json_value(get("arguments"))));
            parts.join(" ")
        }
        LogKind::ToolFinished => {
            let mut parts = vec![format!("tool={}", json_value(get("tool")))];
            if let Some(id) = get("tool_call_id") {
                parts.push(format!("tool_call_id={}", json_value(Some(id))));
            }
            if let Some(duration) = get("duration_ms") {
                parts.push(format!("duration_ms={}", json_value(Some(duration))));
            }
            if let Some(result) = get("result") {
                parts.push(format!("result={}", json_value(Some(result))));
            }
            parts.join(" ")
        }
        LogKind::ToolFailed => {
            let mut parts = vec![format!("tool={}", json_value(get("tool")))];
            if let Some(id) = get("tool_call_id") {
                parts.push(format!("tool_call_id={}", json_value(Some(id))));
            }
            if let Some(duration) = get("duration_ms") {
                parts.push(format!("duration_ms={}", json_value(Some(duration))));
            }
            if let Some(error) = get("error") {
                parts.push(format!("error={}", json_value(Some(error))));
            }
            if let Some(result) = get("result") {
                parts.push(format!("result={}", json_value(Some(result))));
            }
            parts.join(" ")
        }
        LogKind::ValidationStarted => {
            format!("command={}", json_value(get("command")))
        }
        LogKind::ValidationFinished => {
            let mut parts = vec![format!("command={}", json_value(get("command")))];
            if let Some(verdict) = get("verdict") {
                parts.push(format!("verdict={}", json_value(Some(verdict))));
            }
            if let Some(exit_code) = get("exit_code") {
                parts.push(format!("exit_code={}", json_value(Some(exit_code))));
            }
            if let Some(duration) = get("duration_ms") {
                parts.push(format!("duration_ms={}", json_value(Some(duration))));
            }
            if let Some(error) = get("error") {
                parts.push(format!("error={}", json_value(Some(error))));
            }
            parts.join(" ")
        }
        LogKind::AttemptFinished => {
            let mut parts = vec![format!("attempt={}", json_value(get("attempt")))];
            if let Some(outcome) = get("outcome") {
                parts.push(format!("outcome={}", json_value(Some(outcome))));
            }
            if let Some(verdict) = get("validation_verdict") {
                if !verdict.is_null() {
                    parts.push(format!("validation={}", json_value(Some(verdict))));
                }
            }
            if let Some(error) = get("error") {
                if !error.is_null() {
                    parts.push(format!("error={}", json_value(Some(error))));
                }
            }
            parts.join(" ")
        }
        LogKind::TaskFinished => {
            let mut parts = Vec::new();
            for key in ["outcome", "state", "failure_stage", "failure_detail"] {
                if let Some(value) = get(key) {
                    if !value.is_null() {
                        parts.push(format!("{key}={}", json_value(Some(value))));
                    }
                }
            }
            parts.join(" ")
        }
        LogKind::ReviewStarted => {
            let mut parts = Vec::new();
            for key in [
                "round",
                "mode",
                "attempt",
                "reviewer",
                "candidate_identity",
            ] {
                if let Some(value) = get(key) {
                    if !value.is_null() {
                        parts.push(format!("{key}={}", json_value(Some(value))));
                    }
                }
            }
            parts.join(" ")
        }
        LogKind::ReviewFinished => {
            let mut parts = Vec::new();
            for key in [
                "round",
                "mode",
                "attempt",
                "verdict",
                "run_status",
                "exhaustion_cause",
                "candidate_identity",
            ] {
                if let Some(value) = get(key) {
                    if !value.is_null() {
                        parts.push(format!("{key}={}", json_value(Some(value))));
                    }
                }
            }
            parts.join(" ")
        }
        LogKind::ReviewSkipped => {
            let mut parts = Vec::new();
            for key in ["attempt", "reason", "rounds_used", "max_rounds"] {
                if let Some(value) = get(key) {
                    if !value.is_null() {
                        parts.push(format!("{key}={}", json_value(Some(value))));
                    }
                }
            }
            parts.join(" ")
        }
        LogKind::ReviewFailed => {
            let mut parts = Vec::new();
            for key in ["round", "attempt", "error_kind", "detail"] {
                if let Some(value) = get(key) {
                    if !value.is_null() {
                        parts.push(format!("{key}={}", json_value(Some(value))));
                    }
                }
            }
            parts.join(" ")
        }
        LogKind::FindingCreated => {
            let mut parts = Vec::new();
            for key in ["round", "attempt", "id", "origin", "statement", "location"] {
                if let Some(value) = get(key) {
                    if !value.is_null() {
                        parts.push(format!("{key}={}", json_value(Some(value))));
                    }
                }
            }
            parts.join(" ")
        }
        LogKind::FindingResolved | LogKind::FindingRejected => {
            let mut parts = Vec::new();
            for key in ["round", "attempt", "id", "decision", "reason"] {
                if let Some(value) = get(key) {
                    if !value.is_null() {
                        parts.push(format!("{key}={}", json_value(Some(value))));
                    }
                }
            }
            parts.join(" ")
        }
        LogKind::ReviewExhausted => {
            let mut parts = Vec::new();
            for key in ["round", "exhaustion_cause", "strict", "unresolved"] {
                if let Some(value) = get(key) {
                    if !value.is_null() {
                        parts.push(format!("{key}={}", json_value(Some(value))));
                    }
                }
            }
            parts.join(" ")
        }
    }
}

async fn cmd_remove(task: &str) -> Result<std::process::ExitCode> {
    let store = open_store().await?;
    let t = store.withdraw_task(task).await?;
    println!("task {} withdrawn (project {})", t.id, t.project_id);
    Ok(exit_ok())
}

async fn cmd_task_pause(task: &str) -> Result<std::process::ExitCode> {
    let store = open_store().await?;
    let t = crate::lifecycle::pause(&store, task).await?;
    println!("task {} paused (project {})", t.id, t.project_id);
    Ok(exit_ok())
}

async fn cmd_task_resume(task: &str) -> Result<std::process::ExitCode> {
    let store = open_store().await?;
    let t = crate::lifecycle::resume(&store, task).await?;
    println!("task {} resumed (project {})", t.id, t.project_id);
    Ok(exit_ok())
}

async fn cmd_task_retry(task: &str) -> Result<std::process::ExitCode> {
    let store = open_store().await?;
    let t = crate::lifecycle::retry(&store, task).await?;
    println!("task {} retried (project {})", t.id, t.project_id);
    Ok(exit_ok())
}

async fn cmd_task_discard(task: &str) -> Result<std::process::ExitCode> {
    let store = open_store().await?;
    let t = store
        .get_task(task)
        .await?
        .ok_or_else(|| FactoryError::UnknownTask(task.to_string()))?;
    if !confirm_discard(&t)? {
        println!("discard cancelled; task {} unchanged", t.id);
        return Ok(exit_ok());
    }
    let t = crate::lifecycle::discard(&store, task).await?;
    println!("task {} discarded (project {})", t.id, t.project_id);
    Ok(exit_ok())
}

async fn cmd_task_skip(task: &str) -> Result<std::process::ExitCode> {
    let store = open_store().await?;
    let t = crate::lifecycle::skip(&store, task).await?;
    println!("task {} skipped (project {})", t.id, t.project_id);
    Ok(exit_ok())
}

async fn cmd_task_cancel_remaining(task: &str) -> Result<std::process::ExitCode> {
    let store = open_store().await?;
    let cancelled = crate::lifecycle::cancel_remaining(&store, task).await?;
    if cancelled.is_empty() {
        println!("task {} has no pending downstream tasks", task);
    } else {
        println!(
            "task {} remaining tasks cancelled: {}",
            task,
            cancelled.join(", ")
        );
    }
    Ok(exit_ok())
}

async fn cmd_task_insert_fix(
    task: &str,
    file: PathBuf,
    title: Option<String>,
) -> Result<std::process::ExitCode> {
    let specification = std::fs::read_to_string(&file).map_err(|e| {
        FactoryError::user(format!("cannot read specification {}: {e}", file.display()))
    })?;
    let title = title.unwrap_or_else(|| derive_title(&specification, &file));
    let store = open_store().await?;
    let t = crate::lifecycle::insert_fix(&store, task, &title, &specification).await?;
    println!(
        "{}",
        serde_json::json!({
            "task_id": t.id,
            "project": t.project_id,
            "status": display_state(&t),
            "depends_on": t.depends_on,
        })
    );
    Ok(exit_ok())
}

/// Ask `Confirm discard? [y/N]: `. Only `y`/`yes` confirms; Enter, `n`,
/// Ctrl+C and EOF cancel.
fn confirm_discard(t: &crate::storage::TaskRecord) -> Result<bool> {
    use std::io::{BufRead, IsTerminal, Write};
    print!("{}", crate::lifecycle::discard_prompt(t));
    std::io::stdout().flush()?;
    let mut line = String::new();
    let read = std::io::stdin().lock().read_line(&mut line)?;
    // Piped answers are not echoed by the OS; mirror them for scripts.
    if !std::io::stdin().is_terminal() {
        println!("{}", line.trim());
    }
    if read == 0 {
        // EOF: treat as cancellation.
        println!();
        return Ok(false);
    }
    Ok(matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

async fn cmd_history(task: &str, json: bool) -> Result<std::process::ExitCode> {
    let store = open_store().await?;
    if store.get_task(task).await?.is_none() {
        return Err(FactoryError::UnknownTask(task.to_string()));
    }
    let events = store.task_events(task).await?;
    let attempts = store.task_attempts(task).await?;
    let runs = store.advisor_runs(task).await?;
    let mut reports = Vec::new();
    for run in &runs {
        reports.push(
            crate::advisory::build_report(
                &store,
                task,
                &crate::advisory::AdvisoryFilter {
                    run: Some(run.run_number),
                    ..Default::default()
                },
            )
            .await?,
        );
    }
    if json {
        let v = serde_json::json!({
            "task_id": task,
            "events": events,
            "attempts": attempts,
            "advisory_recorded": !reports.is_empty(),
            "advisor_runs": reports,
        });
        println!("{}", serde_json::to_string_pretty(&v).unwrap());
        return Ok(exit_ok());
    }
    println!("{:<22} {:<24} DETAIL", "TIME", "EVENT");
    for e in &events {
        println!(
            "{:<22} {:<24} {}",
            e.at,
            e.kind,
            e.detail.clone().unwrap_or_default()
        );
    }
    if !attempts.is_empty() {
        println!();
        println!(
            "{:<8} {:<12} {:<10} {:<12} DETAIL",
            "ATTEMPT", "OUTCOME", "EXECUTOR", "VALIDATION"
        );
        for a in &attempts {
            println!(
                "{:<8} {:<12} {:<10} {:<12} {}",
                a.attempt_number,
                a.outcome,
                a.executor_success
                    .map(|s| if s { "ok" } else { "failed" })
                    .unwrap_or("-"),
                a.validation_verdict.as_deref().unwrap_or("-"),
                a.error_detail.clone().unwrap_or_default()
            );
        }
    }
    println!();
    if reports.is_empty() {
        println!("advisory review history: not recorded (legacy or pre-Advisor task; not an approval)");
        return Ok(exit_ok());
    }
    for report in &reports {
        print_advisory_run_header(report);
        for round in &report.rounds {
            print_advisory_round(round);
        }
    }
    Ok(exit_ok())
}

async fn cmd_advisory(
    task: &str,
    run: Option<u32>,
    round: Option<u32>,
    finding: Option<String>,
    unresolved: bool,
    json: bool,
) -> Result<std::process::ExitCode> {
    let store = open_store().await?;
    if store.get_task(task).await?.is_none() {
        return Err(FactoryError::UnknownTask(task.to_string()));
    }
    let filter = crate::advisory::AdvisoryFilter {
        run,
        round,
        finding: finding.clone(),
        unresolved,
    };
    let report = crate::advisory::build_report(&store, task, &filter).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
        return Ok(exit_ok());
    }
    if !report.recorded {
        println!(
            "{}: {}",
            task,
            report
                .note
                .as_deref()
                .unwrap_or("no Advisor review records; this is not an approval")
        );
        return Ok(exit_ok());
    }
    print_advisory_run_header(&report);
    for round in &report.rounds {
        print_advisory_round(round);
    }
    if report.findings.is_empty() {
        if let Some(note) = &report.note {
            println!("{note}");
        }
        return Ok(exit_ok());
    }
    if unresolved || finding.is_some() {
        for view in &report.findings {
            print_advisory_finding_detail(view);
        }
    } else {
        println!("findings:");
        for view in &report.findings {
            let location = view
                .location
                .as_deref()
                .map(|location| format!(" location={location}"))
                .unwrap_or_default();
            println!(
                "  {} [{}] origin={} discovered=round {}/attempt {} open_rounds={}{}",
                view.id,
                view.status,
                view.origin,
                view.discovered_round,
                view.discovered_attempt,
                view.open_rounds,
                location
            );
            println!("    statement: {}", view.statement);
            if let Some(last) = view.evaluations.last() {
                println!("    last decision: {} — {}", last.decision, last.reason);
            }
        }
    }
    Ok(exit_ok())
}

fn advisory_outcome_label(outcome: &str) -> &'static str {
    match outcome {
        "approved" => "approved",
        "advisory_warnings" => "completed with advisory warnings",
        "strict_exhaustion" => "strict exhaustion",
        "execution_failure" => "execution failure",
        "skipped" => "skipped review",
        "interrupted" => "interrupted",
        "in_progress" => "in progress",
        _ => "unknown",
    }
}

fn print_advisory_run_header(report: &crate::advisory::AdvisoryReport) {
    if let Some(summary) = &report.run {
        let duration = summary
            .duration_seconds
            .map(|seconds| format!("{seconds}s"))
            .unwrap_or_else(|| "unknown".to_string());
        println!(
            "advisor run {} ({}) — {} [{}] strict={} reviewer={} rounds={}/{} duration={}",
            summary.run_number,
            summary.run_uid,
            summary.status,
            advisory_outcome_label(&summary.review_outcome),
            summary.strict,
            summary.reviewer.as_deref().unwrap_or("-"),
            summary.used_rounds,
            summary.allowed_rounds,
            duration
        );
        if let Some(candidate) = &summary.candidate_identity {
            println!("  candidate: {candidate}");
        }
        if let Some(cause) = &summary.exhaustion_cause {
            println!("  exhaustion_cause: {cause}");
        }
        if let Some(detail) = &summary.error_detail {
            println!("  error: {detail}");
        }
    } else {
        println!("advisor run requested for {} (no summary recorded)", report.task_id);
    }
}

fn print_advisory_round(round: &crate::advisory::AdvisorRoundView) {
    let duration = round
        .duration_seconds
        .map(|seconds| format!("{seconds}s"))
        .unwrap_or_else(|| "unknown".to_string());
    let decision = if round.valid {
        format!(
            "verdict={}",
            round.verdict.as_deref().unwrap_or("unknown")
        )
    } else if round.status == "error" {
        format!(
            "ERROR invalid/failed invocation ({})",
            round.error_kind.as_deref().unwrap_or("error")
        )
    } else {
        format!("STATUS {} (no valid decision)", round.status.to_uppercase())
    };
    println!(
        "  round {} invocation {} at {}: mode={} attempt={} {} duration={} status={} candidate={}",
        round.round_number,
        round.invocation,
        round.started_at,
        round.mode,
        round.attempt_number,
        decision,
        duration,
        round.status,
        round.candidate_identity
    );
    if let Some(detail) = &round.error_detail {
        println!("    error_detail: {detail}");
    }
    if let Some(validation) = &round.validation_outcome {
        println!("    validation: {validation}");
    }
    if let Some(context) = &round.context {
        if let Some(summary) = context.get("repair_summary").and_then(|v| v.as_str()) {
            if !summary.trim().is_empty() {
                println!("    repair_summary: {}", summary.trim());
            }
        }
        if let Some(open_ids) = context.get("open_ids").and_then(|v| v.as_array()) {
            let ids = open_ids
                .iter()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            if !ids.is_empty() {
                println!("    open_ids: {ids}");
            }
        }
    }
    for transition in &round.transitions {
        match transition.action.as_str() {
            "created" => {
                println!(
                    "    + {} created: {}",
                    transition.id,
                    transition.statement.as_deref().unwrap_or("")
                );
            }
            other => {
                println!(
                    "    {} {}: {}",
                    other,
                    transition.id,
                    transition.reason.as_deref().unwrap_or("")
                );
            }
        }
    }
}

fn print_advisory_finding_detail(view: &crate::advisory::AdvisorFindingView) {
    println!(
        "finding {} [{}] run={} origin={} discovered=round {}/attempt {} open_rounds={}",
        view.id,
        view.status,
        view.run_number,
        view.origin,
        view.discovered_round,
        view.discovered_attempt,
        view.open_rounds
    );
    println!("  statement: {}", view.statement);
    println!("  criterion: {}", view.requirement);
    if let Some(location) = &view.location {
        println!("  location: {location}");
    }
    println!("  expected: {}", view.expected);
    println!("  evidence: {}", view.evidence);
    println!("  consequence: {}", view.consequence);
    if let Some(basis) = &view.basis {
        println!("  basis: {basis}");
    }
    if let Some(causal) = &view.causal_evidence {
        println!("  causal_evidence: {causal}");
    }
    if let Some(candidate) = &view.candidate_identity {
        println!("  candidate_identity: {candidate}");
    }
    if let Some(candidate) = &view.first_candidate_identity {
        if view.candidate_identity.as_deref() != Some(candidate.as_str()) {
            println!("  first_candidate: {candidate}");
        }
    }
    if view.evaluations.is_empty() {
        println!("  evaluations: (none recorded)");
    } else {
        println!("  evaluations:");
        for evaluation in &view.evaluations {
            println!(
                "    round {} (review {} attempt {} mode {} candidate {}): {} — {}",
                evaluation.round_number,
                evaluation.review_id,
                evaluation.attempt_number,
                evaluation.mode,
                evaluation.candidate_identity,
                evaluation.decision,
                evaluation.reason
            );
            if let Some(validation) = &evaluation.validation_outcome {
                println!("      validation: {validation}");
            }
        }
    }
    if view.repairs.is_empty() {
        println!("  repair instructions: (none recorded)");
    } else {
        println!("  repairs:");
        for repair in &view.repairs {
            println!(
                "    from round {} to attempt {} (recorded {}):",
                repair.round_number, repair.attempt_number, repair.created_at
            );
            for line in repair.instructions.lines() {
                if !line.trim().is_empty() {
                    println!("      {line}");
                }
            }
            match &repair.execution {
                Some(execution) => {
                    println!(
                        "      execution: outcome={} validation={} finished={}",
                        execution.attempt_outcome.as_deref().unwrap_or("-"),
                        execution.validation_verdict.as_deref().unwrap_or("-"),
                        execution.finished_at
                    );
                    if let Some(error) = &execution.error_detail {
                        println!("      error: {error}");
                    }
                }
                None => println!("      execution: not recorded (no attempt summary)"),
            }
        }
    }
}

async fn cmd_worker(poll_seconds: u64) -> Result<std::process::ExitCode> {
    // Install the shutdown signal handlers before any startup I/O: SQLite
    // open, migrations and configuration loading can take longer than a
    // caller's startup window, and a SIGTERM that arrives before tokio owns
    // the disposition would kill the process with the default action
    // (signal 15) instead of a clean exit.
    let (tx, rx) = tokio::sync::broadcast::channel::<()>(1);
    spawn_shutdown_listener(tx.clone(), tokio::signal::unix::SignalKind::terminate());
    spawn_shutdown_listener(tx.clone(), tokio::signal::unix::SignalKind::interrupt());
    init_tracing();
    let store = open_store().await?;
    let orchestrator =
        Orchestrator::new(store, Git::new(), Arc::new(CommandExecutor::new()));
    // Read the concurrency limit once at startup: an invalid
    // [worker] max_concurrent_tasks fails startup, changes apply on restart.
    let machine = MachineConfig::load()?;
    let mut worker = Worker::new(orchestrator);
    worker.poll_interval = std::time::Duration::from_secs(poll_seconds.max(1));
    worker.max_concurrent_tasks = machine.worker.max_concurrent_tasks;
    worker.run(rx).await?;
    Ok(exit_ok())
}

/// Register `kind` synchronously — tokio installs the OS handler inside
/// `signal()` — then forward the first delivery to the shutdown broadcast.
/// If registration fails, retry once per second until it succeeds.
fn spawn_shutdown_listener(
    tx: tokio::sync::broadcast::Sender<()>,
    kind: tokio::signal::unix::SignalKind,
) {
    match tokio::signal::unix::signal(kind) {
        Ok(mut sig) => {
            tokio::spawn(async move {
                sig.recv().await;
                let _ = tx.send(());
            });
        }
        Err(_) => {
            tokio::spawn(async move {
                loop {
                    match tokio::signal::unix::signal(kind) {
                        Ok(mut sig) => {
                            sig.recv().await;
                            let _ = tx.send(());
                            break;
                        }
                        Err(_) => {
                            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                        }
                    }
                }
            });
        }
    }
}

async fn cmd_mcp() -> Result<std::process::ExitCode> {
    init_tracing();
    let store = open_store().await?;
    mcp::serve(store).await?;
    Ok(exit_ok())
}

fn cmd_service(action: ServiceAction) -> Result<std::process::ExitCode> {
    match action {
        ServiceAction::Install => {
            let path = service::install()?;
            #[cfg(target_os = "linux")]
            {
                println!("installed systemd user service: {}", path.display());
                println!(
                    "worker logs: journalctl --user -u {} (or `factory service logs`)",
                    paths::SYSTEMD_UNIT
                );
            }
            #[cfg(not(target_os = "linux"))]
            {
                println!("installed LaunchAgent: {}", path.display());
                println!("worker logs: {}", paths::logs_dir()?.display());
            }
        }
        ServiceAction::Start => {
            service::start()?;
            #[cfg(target_os = "linux")]
            println!("systemd user service started");
            #[cfg(not(target_os = "linux"))]
            println!("service started");
        }
        ServiceAction::Stop => {
            service::stop()?;
            #[cfg(target_os = "linux")]
            println!("systemd user service stopped");
            #[cfg(not(target_os = "linux"))]
            println!("service stopped");
        }
        ServiceAction::Restart => {
            service::restart()?;
            #[cfg(target_os = "linux")]
            println!("systemd user service restarted");
            #[cfg(not(target_os = "linux"))]
            println!("service restarted");
        }
        ServiceAction::Status => match service::status() {
            Ok(out) => {
                if out.ends_with('\n') || out.is_empty() {
                    print!("{out}");
                } else {
                    println!("{out}");
                }
            }
            #[cfg(target_os = "linux")]
            Err(e) => return Err(e),
            #[cfg(not(target_os = "linux"))]
            Err(e) => println!("service not running: {e}"),
        },
        ServiceAction::Logs { lines } => {
            let out = service::logs(lines)?;
            if out.ends_with('\n') || out.is_empty() {
                print!("{out}");
            } else {
                println!("{out}");
            }
        }
    }
    Ok(exit_ok())
}

fn env_managed_secrets_error(action: &str, name: &str, config: &MachineConfig) -> FactoryError {
    let location = config
        .secrets
        .env_file
        .as_deref()
        .map(|path| format!("the configured secrets env file '{path}'"))
        .unwrap_or_else(|| "the process environment".to_string());
    FactoryError::user(format!(
        "secrets are externally managed because [secrets] backend = \"env\"; `factory secrets {action} {name}` is not allowed and would not modify the read-only env backend. Edit {location} or unset/export the variable directly, then restart the service if it is running. Set backend = \"native\" in the machine config to manage credentials with `factory secrets`."
    ))
}

fn cmd_secrets(action: SecretsAction) -> Result<std::process::ExitCode> {
    let store = NativeCredentialStore;
    let config = MachineConfig::load_runtime()?;
    let env_managed = config.secrets.is_env();
    let secret_err = |e: secrets::SecretError| FactoryError::Secret(e.to_string());
    match action {
        SecretsAction::Set { name } => {
            if env_managed {
                return Err(env_managed_secrets_error("set", &name, &config));
            }
            secrets::validate_secret_name(&name)?;
            #[cfg(any(test, feature = "factory_test_isolation"))]
            NativeCredentialStore::guard_test_access("set", &name).map_err(secret_err)?;
            let value = rpassword::prompt_password(format!("Enter value for {name}: ")).map_err(|e| {
                FactoryError::user(format!("cannot securely prompt for secret '{name}': {e}"))
            })?;
            if value.is_empty() {
                return Err(FactoryError::user("secret value must not be empty"));
            }
            store.set(&name, &value).map_err(secret_err)?;
            println!("secret '{name}' stored in native credential storage");
        }
        SecretsAction::List => {
            cmd_secrets_list(&config, &store)?;
        }
        #[cfg(all(target_os = "linux", any(test, feature = "factory_test_isolation")))]
        SecretsAction::LinuxIntegrationList => {
            if !matches!(
                std::env::var("FACTORY_REQUIRE_LINUX_INTEGRATIONS").as_deref(),
                Ok("1" | "true" | "TRUE" | "yes")
            ) {
                return Err(FactoryError::user(
                    "Linux credential integration is opt-in; set FACTORY_REQUIRE_LINUX_INTEGRATIONS=1",
                ));
            }
            cmd_secrets_list(&config, &secrets::LinuxIntegrationCredentialStore)?;
        }
        SecretsAction::Remove { name } => {
            if env_managed {
                return Err(env_managed_secrets_error("remove", &name, &config));
            }
            secrets::validate_secret_name(&name)?;
            if store.delete(&name).map_err(secret_err)? {
                println!("secret '{name}' removed from native credential storage");
            } else {
                println!("secret '{name}' was not present in native credential storage");
            }
        }
    }
    Ok(exit_ok())
}

fn cmd_secrets_list(
    config: &MachineConfig,
    store: &dyn CredentialStore,
) -> Result<()> {
    let names = config.unique_names();
    if names.is_empty() {
        println!(
            "no secrets configured in {}",
            paths::machine_config_path()?.display()
        );
        return Ok(());
    }
    println!("{:<32} {:<12} {}", "NAME", "CONFIGURED", "AVAILABILITY");
    let mut details = Vec::new();
    for name in names {
        let (available, detail) = secrets::availability_for_config(
            &config.secrets,
            store,
            &name,
            &secrets::system_env,
        );
        println!("{:<32} {:<12} {}", name, "configured", available.label());
        if let Some(detail) = detail {
            details.push(detail);
        }
    }
    for detail in details {
        eprintln!("warning: {detail}");
    }
    Ok(())
}


async fn cmd_notifications(action: NotificationsAction) -> Result<std::process::ExitCode> {
    match action {
        NotificationsAction::Test => {
            let credentials = NativeCredentialStore;
            let sender = crate::notifications::HttpTelegramSender::new();
            let chat_id =
                crate::notifications::run_test_notification(&credentials, &sender).await?;
            println!("test notification sent to chat {chat_id}");
        }
    }
    Ok(exit_ok())
}

fn exit_ok() -> std::process::ExitCode {
    std::process::ExitCode::SUCCESS
}

/// Map errors to distinct exit codes: 1 unexpected, 2 user/actionable.
pub fn exit_for(e: &FactoryError) -> std::process::ExitCode {
    match e {
        FactoryError::User(_)
        | FactoryError::UnknownProject { .. }
        | FactoryError::UnknownExecutor { .. }
        | FactoryError::UnknownTask(_)
        | FactoryError::UnsupportedOperation { .. }
        | FactoryError::WithdrawRejected { .. }
        | FactoryError::TaskActionRejected { .. }
        | FactoryError::TaskConflict { .. }
        | FactoryError::Secret(_)
        | FactoryError::InvalidConfig { .. } => std::process::ExitCode::from(2),
        _ => std::process::ExitCode::FAILURE,
    }
}

