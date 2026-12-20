use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, Subcommand};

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
    /// Register the current Git repository with the factory
    Init,
    /// List registered projects
    Projects,
    /// Submit a Markdown implementation specification
    Submit {
        /// Path to the Markdown specification file
        file: PathBuf,
        /// Target project (defaults to the registered repository of the current directory)
        #[arg(long)]
        project: Option<String>,
        /// Task title (defaults to the first Markdown heading or file stem)
        #[arg(long)]
        title: Option<String>,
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
    /// Show execution history events for a task
    History {
        /// Task identifier
        task: String,
    },
    /// Display collected execution logs for a task
    Logs {
        /// Task identifier, e.g. TASK-042
        task: String,
        /// Stream new output while the task is running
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
    /// Manage the task lifecycle: pause, resume, retry, discard
    Task {
        #[command(subcommand)]
        action: TaskAction,
    },
    /// Manage the launchd background service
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
    /// Remove a secret from the OS native credential store
    Remove {
        /// Environment variable name, e.g. TYPESAFE_API_KEY
        name: String,
    },
}

#[derive(Subcommand)]
pub enum ServiceAction {
    /// Install and start the LaunchAgent
    Install,
    /// Start (kickstart) the service
    Start,
    /// Stop (bootout) the service
    Stop,
    /// Restart the service
    Restart,
    /// Print launchd service status
    Status,
    /// Tail worker logs
    Logs {
        #[arg(long, default_value_t = 40)]
        lines: usize,
    },
}

pub async fn run(cli: Cli) -> Result<std::process::ExitCode> {
    match cli.command {
        Commands::Init => cmd_init().await,
        Commands::Projects => cmd_projects().await,
        Commands::Submit { file, project, title } => cmd_submit(file, project, title).await,
        Commands::List { project, json } => cmd_list(project, json).await,
        Commands::Show { task, json } => cmd_show(&task, json).await,
        Commands::Remove { task } => cmd_remove(&task).await,
        Commands::History { task } => cmd_history(&task).await,
        Commands::Logs { task, follow } => cmd_logs(&task, follow).await,
        Commands::Worker { poll_seconds } => cmd_worker(poll_seconds).await,
        Commands::Mcp => cmd_mcp().await,
        Commands::Task { action } => match action {
            TaskAction::Pause { task } => cmd_task_pause(&task).await,
            TaskAction::Resume { task } => cmd_task_resume(&task).await,
            TaskAction::Retry { task } => cmd_task_retry(&task).await,
            TaskAction::Discard { task } => cmd_task_discard(&task).await,
        },
        Commands::Service { action } => cmd_service(action),
        Commands::Secrets { action } => cmd_secrets(action),
        Commands::Notifications { action } => cmd_notifications(action).await,
    }
}

async fn open_store() -> Result<Store> {
    paths::ensure_storage()?;
    Store::open(&paths::database_path()?).await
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
        println!("  review executor.command before submitting tasks");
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
    let task = projects.submit(&project_id, &title, &specification).await?;
    println!(
        "{}",
        serde_json::json!({ "task_id": task.id, "project": task.project_id, "status": "queued" })
    );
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
                    "attempts_used": t.attempts_used,
                    "max_attempts": t.max_attempts,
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
    println!("{:<10} {:<16} {:<12} {}", "TASK", "PROJECT", "STATE", "TITLE");
    for t in &tasks {
        println!("{:<10} {:<16} {:<12} {}", t.id, t.project_id, display_state(t), t.title);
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
            "validation": t.validation_json.as_ref().and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok()),
            "executor_output_tail": t.executor_output_tail,
            "attempts": attempts,
            "events": events,
        });
        println!("{}", serde_json::to_string_pretty(&v).unwrap());
        return Ok(exit_ok());
    }
    println!("task:        {}", t.id);
    println!("project:     {}", t.project_id);
    println!("title:       {}", t.title);
    println!("state:       {}", display_state(&t));
    if let Some(o) = &t.outcome {
        println!("outcome:     {o}");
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

async fn cmd_logs(task: &str, follow: bool) -> Result<std::process::ExitCode> {
    let store = open_store().await?;
    let t = store
        .get_task(task)
        .await?
        .ok_or_else(|| FactoryError::UnknownTask(task.to_string()))?;
    let path = paths::task_log_path(&t.id)?;

    if !follow {
        match std::fs::read(&path) {
            Ok(bytes) => write_stdout(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("no execution logs for {}", t.id);
            }
            Err(e) => return Err(e.into()),
        }
        return Ok(exit_ok());
    }

    let mut offset = 0u64;
    loop {
        offset = stream_new_log_bytes(&path, offset)?;
        let active = match store.get_task(&t.id).await? {
            Some(current) => matches!(
                current.state,
                crate::task::TaskState::Queued
                    | crate::task::TaskState::Running
                    | crate::task::TaskState::Validating
            ),
            None => false,
        };
        if !active {
            // Drain anything written between the last read and the state check.
            stream_new_log_bytes(&path, offset)?;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    Ok(exit_ok())
}

fn write_stdout(bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    out.write_all(bytes)?;
    out.flush()?;
    Ok(())
}

/// Copy log bytes from `offset` onward to stdout, returning the new offset.
fn stream_new_log_bytes(path: &std::path::Path, mut offset: u64) -> Result<u64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(offset),
        Err(e) => return Err(e.into()),
    };
    let len = file.metadata()?.len();
    if len < offset {
        // File was recreated/truncated; start over.
        offset = 0;
    }
    if len == offset {
        return Ok(offset);
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    write_stdout(&buf)?;
    Ok(offset + buf.len() as u64)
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

async fn cmd_history(task: &str) -> Result<std::process::ExitCode> {
    let store = open_store().await?;
    if store.get_task(task).await?.is_none() {
        return Err(FactoryError::UnknownTask(task.to_string()));
    }
    let events = store.task_events(task).await?;
    println!("{:<22} {:<24} DETAIL", "TIME", "EVENT");
    for e in &events {
        println!(
            "{:<22} {:<24} {}",
            e.at,
            e.kind,
            e.detail.clone().unwrap_or_default()
        );
    }
    let attempts = store.task_attempts(task).await?;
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
    Ok(exit_ok())
}

async fn cmd_worker(poll_seconds: u64) -> Result<std::process::ExitCode> {
    init_tracing();
    let store = open_store().await?;
    let orchestrator =
        Orchestrator::new(store, Git::new(), Arc::new(CommandExecutor::new()));
    let worker = Worker::new(orchestrator);
    let mut worker = worker;
    worker.poll_interval = std::time::Duration::from_secs(poll_seconds.max(1));
    // Graceful shutdown on SIGTERM/SIGINT (launchd bootout sends SIGTERM).
    let (tx, rx) = tokio::sync::broadcast::channel::<()>(1);
    let term_tx = tx.clone();
    tokio::spawn(async move {
        loop {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut sig) => {
                    sig.recv().await;
                    let _ = term_tx.send(());
                    break;
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_secs(1)).await,
            }
        }
    });
    let int_tx = tx.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = int_tx.send(());
        }
    });
    worker.run(rx).await?;
    Ok(exit_ok())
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
            let plist = service::install()?;
            println!("installed LaunchAgent: {}", plist.display());
            println!("worker logs: {}", paths::logs_dir()?.display());
        }
        ServiceAction::Start => {
            service::start()?;
            println!("service started");
        }
        ServiceAction::Stop => {
            service::stop()?;
            println!("service stopped");
        }
        ServiceAction::Restart => {
            service::restart()?;
            println!("service restarted");
        }
        ServiceAction::Status => match service::status() {
            Ok(out) => print!("{out}"),
            Err(e) => println!("service not running: {e}"),
        },
        ServiceAction::Logs { lines } => {
            let log = paths::logs_dir()?.join("worker.log");
            let err_log = paths::logs_dir()?.join("worker.err.log");
            for path in [log, err_log] {
                match std::fs::read_to_string(&path) {
                    Ok(content) => {
                        println!("==> {} <==", path.display());
                        let all: Vec<&str> = content.lines().collect();
                        let start = all.len().saturating_sub(lines);
                        for line in &all[start..] {
                            println!("{line}");
                        }
                    }
                    Err(_) => println!("==> {} <== (no log yet)", path.display()),
                }
            }
        }
    }
    Ok(exit_ok())
}

fn cmd_secrets(action: SecretsAction) -> Result<std::process::ExitCode> {
    let store = NativeCredentialStore;
    let secret_err = |e: secrets::SecretError| FactoryError::Secret(e.to_string());
    match action {
        SecretsAction::Set { name } => {
            secrets::validate_secret_name(&name)?;
            let value = rpassword::prompt_password(format!("Enter value for {name}: "))
                .map_err(|e| {
                    FactoryError::user(format!("cannot securely prompt for secret '{name}': {e}"))
                })?;
            if value.is_empty() {
                return Err(FactoryError::user("secret value must not be empty"));
            }
            store.set(&name, &value).map_err(secret_err)?;
            println!("secret '{name}' stored in native credential storage");
        }
        SecretsAction::List => {
            let config = MachineConfig::load()?;
            let names = config.unique_names();
            if names.is_empty() {
                println!(
                    "no secrets configured in {}",
                    paths::machine_config_path()?.display()
                );
                return Ok(exit_ok());
            }
            println!("{:<32} {:<12} {}", "NAME", "CONFIGURED", "AVAILABILITY");
            let mut details = Vec::new();
            for name in names {
                let (available, detail) = secrets::availability(&store, &name);
                println!("{:<32} {:<12} {}", name, "configured", available.label());
                if let Some(detail) = detail {
                    details.push(detail);
                }
            }
            for detail in details {
                eprintln!("warning: {detail}");
            }
        }
        SecretsAction::Remove { name } => {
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

