use std::path::PathBuf;

use crate::error::{FactoryError, Result};

/// Root of all persistent factory state.
///
/// `FACTORY_HOME` overrides the platform default (macOS Application Support,
/// Linux XDG data directory) so tests and non-standard installs can redirect
/// storage without code changes. On Linux, when `FACTORY_HOME` is unset or
/// empty, a nonempty `XDG_DATA_HOME` selects `$XDG_DATA_HOME/factory`,
/// otherwise `~/.local/share/factory`.
pub fn factory_home() -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let factory_home = std::env::var_os("FACTORY_HOME");
        let xdg_data_home = std::env::var_os("XDG_DATA_HOME");
        let home = dirs::home_dir();
        return linux_home_from(
            factory_home.as_ref().map(|value| value.as_os_str()),
            xdg_data_home.as_ref().map(|value| value.as_os_str()),
            home.as_deref(),
        );
    }
    #[cfg(not(target_os = "linux"))]
    {
        if let Some(dir) = nonempty_env_path("FACTORY_HOME") {
            return Ok(dir);
        }
        let base = dirs::home_dir().ok_or_else(|| {
            FactoryError::user("cannot determine home directory; set FACTORY_HOME explicitly")
        })?;
        Ok(base.join("Library").join("Application Support").join("factory"))
    }
}

#[cfg(target_os = "linux")]
pub fn linux_home_from(
    factory_home: Option<&std::ffi::OsStr>,
    xdg_data_home: Option<&std::ffi::OsStr>,
    home: Option<&std::path::Path>,
) -> Result<PathBuf> {
    if let Some(dir) = factory_home {
        if !dir.is_empty() {
            return Ok(PathBuf::from(dir));
        }
    }
    if let Some(xdg) = xdg_data_home {
        if !xdg.is_empty() {
            return Ok(PathBuf::from(xdg).join("factory"));
        }
    }
    match home {
        Some(home) => Ok(home.join(".local").join("share").join("factory")),
        None => Err(FactoryError::user(
            "cannot determine home directory; set FACTORY_HOME explicitly",
        )),
    }
}

fn nonempty_env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).and_then(|value| {
        if value.is_empty() {
            None
        } else {
            Some(PathBuf::from(value))
        }
    })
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

/// Directory holding worker logs for the background service.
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

/// File holding the executor process group ID while a task executes.
pub fn task_pid_path(task_id: &str) -> Result<PathBuf> {
    Ok(task_logs_dir()?.join(format!("{task_id}.pid")))
}

/// Sidecar identity metadata for an executor pid file, used to detect stale
/// pid files whose pid number has been reused by an unrelated process.
pub fn task_pid_meta_path(task_id: &str) -> Result<PathBuf> {
    Ok(task_logs_dir()?.join(format!("{task_id}.pid.meta")))
}

/// Stable cross-process lock file for one task's ownership handoff and
/// workspace/Git mutations. Lives outside the removable task workspace.
pub fn task_lock_path(task_id: &str) -> Result<PathBuf> {
    let mut name = String::with_capacity(task_id.len() * 2 + 5);
    for byte in task_id.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' {
            name.push(byte as char);
        } else {
            name.push_str(&format!("%{byte:02x}"));
        }
    }
    name.push_str(".lock");
    Ok(factory_home()?.join("locks").join("tasks").join(name))
}

/// Ensure the persistent storage layout exists (idempotent).
pub fn ensure_storage() -> Result<()> {
    std::fs::create_dir_all(factory_home()?)?;
    std::fs::create_dir_all(worktrees_root()?)?;
    std::fs::create_dir_all(logs_dir()?)?;
    std::fs::create_dir_all(task_logs_dir()?)?;
    Ok(())
}

/// LaunchAgent label for the macOS background worker.
#[cfg(target_os = "macos")]
pub const LAUNCHD_LABEL: &str = "com.codefactory.worker";

#[cfg(target_os = "macos")]
pub fn launch_agent_path() -> Result<PathBuf> {
    let home = dirs::home_dir()
        .ok_or_else(|| FactoryError::user("cannot determine home directory for LaunchAgent"))?;
    Ok(home
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist")))
}

/// systemd user unit name for the Linux background worker.
#[cfg(target_os = "linux")]
pub const SYSTEMD_UNIT: &str = "factory-worker.service";

/// Default systemd user unit path: `$XDG_CONFIG_HOME/systemd/user/` when
/// `XDG_CONFIG_HOME` is nonempty, otherwise `~/.config/systemd/user/`.
#[cfg(target_os = "linux")]
pub fn systemd_unit_path() -> Result<PathBuf> {
    if let Some(config_home) = nonempty_env_path("XDG_CONFIG_HOME") {
        return Ok(config_home
            .join("systemd")
            .join("user")
            .join(SYSTEMD_UNIT));
    }
    let home = dirs::home_dir()
        .ok_or_else(|| FactoryError::user("cannot determine home directory for systemd unit"))?;
    Ok(home
        .join(".config")
        .join("systemd")
        .join("user")
        .join(SYSTEMD_UNIT))
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_storage_resolution_order() {
        use std::ffi::OsStr;
        use std::path::Path;

        let home = Path::new("/home/test");
        assert_eq!(
            linux_home_from(Some(OsStr::new("/opt/factory")), Some(OsStr::new("/xdg")), Some(home))
                .unwrap(),
            PathBuf::from("/opt/factory")
        );
        assert_eq!(
            linux_home_from(Some(OsStr::new("")), Some(OsStr::new("/xdg")), Some(home)).unwrap(),
            PathBuf::from("/xdg/factory")
        );
        assert_eq!(
            linux_home_from(None, Some(OsStr::new("")), Some(home)).unwrap(),
            PathBuf::from("/home/test/.local/share/factory")
        );
        assert_eq!(
            linux_home_from(None, None, Some(home)).unwrap(),
            PathBuf::from("/home/test/.local/share/factory")
        );
        assert!(linux_home_from(None, None, None).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn systemd_unit_default_path_is_under_config_home() {
        let path = systemd_unit_path().unwrap();
        assert!(path.ends_with("systemd/user/factory-worker.service"), "{}", path.display());
    }
}
