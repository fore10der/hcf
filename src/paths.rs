use std::path::PathBuf;

use crate::error::{FactoryError, Result};

/// Root of all persistent factory state.
///
/// `FACTORY_HOME` overrides the default macOS Application Support location so
/// tests and non-standard installs can redirect storage without code changes.
pub fn factory_home() -> Result<PathBuf> {
    if let Ok(dir) = std::env::var("FACTORY_HOME") {
        if !dir.is_empty() {
            return Ok(PathBuf::from(dir));
        }
    }
    let base = dirs::home_dir().ok_or_else(|| {
        FactoryError::user("cannot determine home directory; set FACTORY_HOME explicitly")
    })?;
    Ok(base.join("Library").join("Application Support").join("factory"))
}

/// Authoritative SQLite inbox and task store.
pub fn database_path() -> Result<PathBuf> {
    Ok(factory_home()?.join("factory.db"))
}

/// Machine-local configuration, including the secret injection allowlist.
pub fn machine_config_path() -> Result<PathBuf> {
    Ok(factory_home()?.join("config.toml"))
}

/// Directory holding per-task execution worktrees.
pub fn worktrees_root() -> Result<PathBuf> {
    Ok(factory_home()?.join("worktrees"))
}

/// Directory holding worker logs for the launchd service.
pub fn logs_dir() -> Result<PathBuf> {
    Ok(factory_home()?.join("logs"))
}

/// Directory holding per-task execution logs owned by the Factory.
pub fn task_logs_dir() -> Result<PathBuf> {
    Ok(logs_dir()?.join("tasks"))
}

/// Path of the complete execution log for one task.
pub fn task_log_path(task_id: &str) -> Result<PathBuf> {
    Ok(task_logs_dir()?.join(format!("{task_id}.log")))
}

/// Append-only local log of owner lifecycle transitions (pause/resume/
/// retry/discard). Lives outside the database so discard logs survive the
/// deletion of the task row.
pub fn lifecycle_log_path() -> Result<PathBuf> {
    Ok(logs_dir()?.join("lifecycle.log"))
}

/// File holding the executor child pid while a task executes.
pub fn task_pid_path(task_id: &str) -> Result<PathBuf> {
    Ok(task_logs_dir()?.join(format!("{task_id}.pid")))
}

/// Ensure the persistent storage layout exists (idempotent).
pub fn ensure_storage() -> Result<()> {
    std::fs::create_dir_all(factory_home()?)?;
    std::fs::create_dir_all(worktrees_root()?)?;
    std::fs::create_dir_all(logs_dir()?)?;
    std::fs::create_dir_all(task_logs_dir()?)?;
    Ok(())
}

/// LaunchAgent label for the background worker.
pub const LAUNCHD_LABEL: &str = "com.codefactory.worker";

pub fn launch_agent_path() -> Result<PathBuf> {
    let home = dirs::home_dir()
        .ok_or_else(|| FactoryError::user("cannot determine home directory for LaunchAgent"))?;
    Ok(home
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist")))
}
