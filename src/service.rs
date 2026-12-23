//! Background worker service management.
//!
//! macOS uses launchd LaunchAgents (`launchctl`); Linux uses systemd user
//! services (`systemctl --user`). The platform implementation is selected at
//! compile time; there is no runtime backend selection or daemon fallback.

use crate::error::Result;
use std::path::PathBuf;

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use crate::error::FactoryError;
    use crate::paths;

    /// macOS launchd LaunchAgent management for the background worker.
    pub const PLIST_TEMPLATE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{executable}</string>
        <string>worker</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>StandardOutPath</key>
    <string>{log_out}</string>
    <key>StandardErrorPath</key>
    <string>{log_err}</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>{path}</string>
        <key>FACTORY_HOME</key>
        <string>{home}</string>
    </dict>
</dict>
</plist>
"#;

    pub fn plist_contents() -> Result<String> {
        let exe = std::env::current_exe()
            .map_err(|e| FactoryError::user(format!("cannot locate factory executable: {e}")))?;
        let home = paths::factory_home()?;
        let logs = paths::logs_dir()?;
        // launchd starts with a minimal PATH; include common Homebrew and user
        // locations so executor commands resolve like they do in a terminal.
        let path = std::env::var("PATH").unwrap_or_else(|_| String::new());
        let augmented = format!(
            "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin{}{}",
            if path.is_empty() {
                String::new()
            } else {
                format!(":{path}")
            },
            dirs::home_dir()
                .map(|h| format!(":{}", h.join(".local/bin").display()))
                .unwrap_or_default()
        );
        Ok(plist_contents_for(&exe, &home, &logs, &augmented))
    }

    fn plist_contents_for(
        executable: &std::path::Path,
        home: &std::path::Path,
        logs: &std::path::Path,
        path: &str,
    ) -> String {
        PLIST_TEMPLATE
            .replace("{label}", paths::LAUNCHD_LABEL)
            .replace("{executable}", &executable.display().to_string())
            .replace(
                "{log_out}",
                &logs.join("worker.log").display().to_string(),
            )
            .replace(
                "{log_err}",
                &logs.join("worker.err.log").display().to_string(),
            )
            .replace("{path}", path)
            .replace("{home}", &home.display().to_string())
    }

    pub fn install() -> Result<PathBuf> {
        paths::ensure_storage()?;
        let plist = paths::launch_agent_path()?;
        if let Some(dir) = plist.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let contents = plist_contents()?;
        let changed = std::fs::read_to_string(&plist)
            .map(|old| old != contents)
            .unwrap_or(true);
        if changed {
            std::fs::write(&plist, &contents)?;
        }
        // (Re)load the agent. bootout may fail when not loaded; ignore.
        let _ = run_launchctl(&["bootout", &target()]);
        run_launchctl(&["bootstrap", &domain(), &plist.display().to_string()])?;
        Ok(plist)
    }

    pub fn start() -> Result<()> {
        run_launchctl(&["kickstart", "-k", &target()])?;
        Ok(())
    }

    pub fn stop() -> Result<()> {
        run_launchctl(&["bootout", &target()])?;
        Ok(())
    }

    pub fn restart() -> Result<()> {
        // kickstart -k restarts in place; fall back to bootout+bootstrap.
        match run_launchctl(&["kickstart", "-k", &target()]) {
            Ok(_) => Ok(()),
            Err(_) => {
                stop()?;
                let plist = paths::launch_agent_path()?;
                run_launchctl(&["bootstrap", &domain(), &plist.display().to_string()])?;
                Ok(())
            }
        }
    }

    pub fn status() -> Result<String> {
        let out = run_launchctl_capture(&["print", &target()])?;
        Ok(out)
    }

    pub fn is_installed() -> Result<bool> {
        Ok(paths::launch_agent_path()?.exists())
    }

    pub fn logs(lines: usize) -> Result<String> {
        let log = paths::logs_dir()?.join("worker.log");
        let err_log = paths::logs_dir()?.join("worker.err.log");
        let mut out = String::new();
        for path in [log, err_log] {
            match std::fs::read_to_string(&path) {
                Ok(content) => {
                    out.push_str(&format!("==> {} <==\n", path.display()));
                    let all: Vec<&str> = content.lines().collect();
                    let start = all.len().saturating_sub(lines);
                    for line in &all[start..] {
                        out.push_str(line);
                        out.push('\n');
                    }
                }
                Err(_) => {
                    out.push_str(&format!("==> {} <== (no log yet)\n", path.display()));
                }
            }
        }
        Ok(out)
    }

    fn uid() -> u32 {
        unsafe { ::libc::getuid() }
    }

    fn domain() -> String {
        format!("gui/{}", uid())
    }

    fn target() -> String {
        format!("gui/{}/{}", uid(), paths::LAUNCHD_LABEL)
    }

    fn run_launchctl(args: &[&str]) -> Result<()> {
        let out = std::process::Command::new("launchctl")
            .args(args)
            .output()?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            return Err(FactoryError::user(format!(
                "launchctl {} failed: {}",
                args.join(" "),
                if stderr.is_empty() { stdout } else { stderr }
            )));
        }
        Ok(())
    }

    fn run_launchctl_capture(args: &[&str]) -> Result<String> {
        let out = std::process::Command::new("launchctl")
            .args(args)
            .output()?;
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(FactoryError::user(format!(
                "launchctl {} failed: {}",
                args.join(" "),
                if stderr.is_empty() { &stdout } else { &stderr }
            )));
        }
        Ok(stdout)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn plist_embeds_resolved_home_and_logs() {
            let plist = plist_contents_for(
                std::path::Path::new("/opt/Code Factory/bin/factory"),
                std::path::Path::new("/Users/test/.factory"),
                std::path::Path::new("/Users/test/.factory/logs"),
                "/opt/homebrew/bin:/usr/bin:/bin",
            );
            assert!(
                plist.contains(
                    "<key>FACTORY_HOME</key>\n        <string>/Users/test/.factory</string>"
                ),
                "{plist}"
            );
            assert!(
                plist.contains("<string>/Users/test/.factory/logs/worker.log</string>"),
                "{plist}"
            );
            assert!(
                plist.contains("<string>/Users/test/.factory/logs/worker.err.log</string>"),
                "{plist}"
            );
        }

        #[test]
        fn plist_embeds_override_home() {
            let plist = plist_contents_for(
                std::path::Path::new("/usr/local/bin/factory"),
                std::path::Path::new("/custom/factory home"),
                std::path::Path::new("/custom/factory home/logs"),
                "/usr/bin:/bin",
            );
            assert!(
                plist.contains(
                    "<key>FACTORY_HOME</key>\n        <string>/custom/factory home</string>"
                ),
                "{plist}"
            );
            assert!(
                plist.contains("<string>/custom/factory home/logs/worker.log</string>"),
                "{plist}"
            );
        }

        #[test]
        fn launch_agent_location_is_unchanged() {
            let path = paths::launch_agent_path().unwrap();
            assert!(
                path.ends_with("Library/LaunchAgents/com.codefactory.worker.plist"),
                "{}",
                path.display()
            );
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::error::FactoryError;
    use crate::paths;
    use std::collections::BTreeSet;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command as StdCommand, Stdio};

    pub const SYSTEMD_UNIT: &str = paths::SYSTEMD_UNIT;

    fn find_in_path(name: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path) {
            let dir = if dir.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                dir
            };
            let candidate = dir.join(name);
            let meta = match std::fs::metadata(&candidate) {
                Ok(meta) => meta,
                Err(_) => continue,
            };
            if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
                continue;
            }
            return Some(candidate);
        }
        None
    }

    fn resolved_home() -> Result<PathBuf> {
        let home = paths::factory_home()?;
        if home.is_absolute() {
            Ok(home)
        } else {
            Ok(std::env::current_dir()?.join(home))
        }
    }

    fn check_user_manager() -> Result<PathBuf> {
        let bin = find_in_path("systemctl").ok_or_else(|| {
            FactoryError::user(
                "systemd user services require `systemctl`, but it was not found on PATH; install systemd (Ubuntu/Debian: `sudo apt install systemd`; Fedora: `sudo dnf install systemd`) or run `factory worker` in the foreground",
            )
        })?;
        let out = StdCommand::new(&bin)
            .args(["--user", "show-environment"])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| {
                FactoryError::user(format!(
                    "failed to execute systemctl --user show-environment: {e}; ensure systemd is installed and run `factory worker` in the foreground if no systemd user manager is available"
                ))
            })?;
        if out.status.success() {
            return Ok(bin);
        }
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        let lower = detail.to_ascii_lowercase();
        let hint = if lower.contains("connect")
            || lower.contains("bus")
            || lower.contains("medium")
            || lower.contains("runtime")
            || lower.contains("session")
        {
            "the systemd user manager or user session is not accessible; log in as a systemd user session (ensure XDG_RUNTIME_DIR and DBUS_SESSION_BUS_ADDRESS are set, or enable lingering with `loginctl enable-linger \"$USER\"` for headless startup) or run `factory worker` in the foreground"
        } else {
            "the systemd user manager is unavailable or no user session is active; ensure a systemd user manager is running for this user or run `factory worker` in the foreground"
        };
        let detail = if detail.is_empty() {
            "systemctl exited with a nonzero status and no diagnostic".to_string()
        } else {
            detail
        };
        Err(FactoryError::user(format!(
            "systemd user manager is not accessible: {detail}; {hint}"
        )))
    }

    fn require_installed() -> Result<PathBuf> {
        let path = paths::systemd_unit_path()?;
        if !path.exists() {
            return Err(FactoryError::user(format!(
                "factory-worker.service is not installed at {}; run `factory service install`",
                path.display()
            )));
        }
        Ok(path)
    }

    fn run_systemctl(bin: &Path, operation: &str, args: &[&str]) -> Result<String> {
        let out = StdCommand::new(bin)
            .arg("--user")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| {
                FactoryError::user(format!(
                    "failed to {operation} factory-worker.service: cannot execute systemctl: {e}; ensure systemd is installed or run `factory worker` in the foreground"
                ))
            })?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).to_string());
        }
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        let unit_path = paths::systemd_unit_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "~/.config/systemd/user/factory-worker.service".to_string());
        Err(FactoryError::user(format!(
            "failed to {operation} factory-worker.service via systemctl --user: {detail}; verify the unit at {unit_path} (`systemd-analyze --user verify {unit_path}`), inspect `journalctl --user -u factory-worker.service`, or run `factory worker` in the foreground"
        )))
    }

    pub fn unit_contents(executable: &Path, home: &Path) -> Result<String> {
        let path = worker_path();
        Ok(unit_contents_for(executable, home, &path, uid()))
    }

    pub fn unit_contents_for(
        executable: &Path,
        home: &Path,
        path_env: &str,
        uid: u32,
    ) -> String {
        let exec = escape_exec_arg(&executable.display().to_string());
        let home = escape_env_value(&home.display().to_string());
        let path = escape_env_value(path_env);
        let user_home = dirs::home_dir()
            .map(|dir| {
                format!(
                    "Environment=\"HOME={}\"\n",
                    escape_env_value(&dir.display().to_string())
                )
            })
            .unwrap_or_default();
        let bus = format!("unix:path=/run/user/{uid}/bus");
        format!(
            "[Unit]\n\
Description=Code Factory Worker\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart={exec} worker\n\
Restart=on-failure\n\
RestartSec=5\n\
KillMode=control-group\n\
TimeoutStopSec=30\n\
Environment=\"FACTORY_HOME={home}\"\n\
Environment=\"PATH={path}\"\n\
{user_home}\
Environment=\"DBUS_SESSION_BUS_ADDRESS={bus}\"\n\
StandardOutput=journal\n\
StandardError=journal\n\
\n\
[Install]\n\
WantedBy=default.target\n"
        )
    }

    fn escape_env_value(value: &str) -> String {
        value
            .replace('%', "%%")
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    }

    fn escape_exec_arg(value: &str) -> String {
        let needs_quotes = value
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'));
        let escaped = value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
            .replace('$', "$$");
        if needs_quotes {
            format!("\"{escaped}\"")
        } else {
            escaped
        }
    }

    fn worker_path() -> String {
        let mut entries: Vec<String> = Vec::new();
        if let Some(home) = dirs::home_dir() {
            entries.push(home.join(".local").join("bin").display().to_string());
            entries.push(home.join(".cargo").join("bin").display().to_string());
        }
        entries.push("/usr/local/bin".to_string());
        entries.push("/usr/bin".to_string());
        entries.push("/bin".to_string());
        if let Ok(current) = std::env::var("PATH") {
            for entry in current.split(':') {
                if !entry.is_empty() {
                    entries.push(entry.to_string());
                }
            }
        }
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for entry in entries {
            if seen.insert(entry.clone()) {
                out.push(entry);
            }
        }
        out.join(":")
    }

    fn uid() -> u32 {
        unsafe { ::libc::getuid() }
    }

    pub fn install() -> Result<PathBuf> {
        let bin = check_user_manager()?;
        paths::ensure_storage()?;
        let exe = std::env::current_exe()
            .map_err(|e| FactoryError::user(format!("cannot locate factory executable: {e}")))?;
        let home = resolved_home()?;
        let unit_path = paths::systemd_unit_path()?;
        if let Some(dir) = unit_path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| {
                FactoryError::user(format!(
                    "cannot create systemd user unit directory {}: {e}",
                    dir.display()
                ))
            })?;
        }
        let contents = unit_contents(&exe, &home)?;
        let changed = std::fs::read_to_string(&unit_path)
            .map(|old| old != contents)
            .unwrap_or(true);
        if changed {
            std::fs::write(&unit_path, &contents).map_err(|e| {
                FactoryError::user(format!(
                    "cannot write systemd user unit {}: {e}",
                    unit_path.display()
                ))
            })?;
        }
        run_systemctl(&bin, "reload the user manager", &["daemon-reload"])?;
        run_systemctl(&bin, "enable", &["enable", SYSTEMD_UNIT])?;
        // Restart starts an inactive worker and applies an updated definition
        // to a running worker without creating duplicate units/processes.
        run_systemctl(&bin, "start", &["restart", SYSTEMD_UNIT])?;
        Ok(unit_path)
    }

    pub fn start() -> Result<()> {
        let bin = check_user_manager()?;
        require_installed()?;
        run_systemctl(&bin, "start", &["start", SYSTEMD_UNIT])?;
        Ok(())
    }

    pub fn stop() -> Result<()> {
        let bin = check_user_manager()?;
        require_installed()?;
        run_systemctl(&bin, "stop", &["stop", SYSTEMD_UNIT])?;
        Ok(())
    }

    pub fn restart() -> Result<()> {
        let bin = check_user_manager()?;
        require_installed()?;
        run_systemctl(&bin, "restart", &["restart", SYSTEMD_UNIT])?;
        Ok(())
    }

    pub fn status() -> Result<String> {
        let bin = check_user_manager()?;
        require_installed()?;
        let out = StdCommand::new(&bin)
            .args(["--user", "status", "--no-pager", "--full", SYSTEMD_UNIT])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| {
                FactoryError::user(format!(
                    "failed to query factory-worker.service status: cannot execute systemctl: {e}; run `factory worker` in the foreground if no systemd user manager is available"
                ))
            })?;
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        let combined = if stdout.trim().is_empty() {
            stderr.clone()
        } else if stderr.trim().is_empty() {
            stdout.clone()
        } else {
            format!("{stdout}{stderr}")
        };
        let lower = combined.to_ascii_lowercase();
        if out.status.success() || out.status.code() == Some(3) {
            if combined.trim().is_empty() {
                return Ok("factory-worker.service: inactive\n".to_string());
            }
            return Ok(ensure_newline(combined));
        }
        if out.status.code() == Some(4)
            || lower.contains("could not be found")
            || lower.contains("not found")
            || lower.contains("no such unit")
        {
            let detail = if combined.trim().is_empty() {
                "unit not loaded".to_string()
            } else {
                combined.trim().to_string()
            };
            return Err(FactoryError::user(format!(
                "factory-worker.service is not installed or not loaded in the systemd user manager: {detail}; run `factory service install`"
            )));
        }
        let detail = if combined.trim().is_empty() {
            format!("systemctl exited with status {}", out.status)
        } else {
            combined.trim().to_string()
        };
        Err(FactoryError::user(format!(
            "systemd user service status failed: {detail}; inspect `journalctl --user -u factory-worker.service` or run `factory worker` in the foreground"
        )))
    }

    pub fn is_installed() -> Result<bool> {
        Ok(paths::systemd_unit_path()?.exists())
    }

    pub fn logs(lines: usize) -> Result<String> {
        let journalctl = find_in_path("journalctl").ok_or_else(|| {
            FactoryError::user(
                "`journalctl` was not found on PATH; install systemd (package `systemd`) to read worker journal logs, or run `factory worker` in the foreground and watch its output",
            )
        })?;
        if !paths::systemd_unit_path()?.exists() {
            return Err(FactoryError::user(
                "factory-worker.service is not installed; run `factory service install` before requesting worker logs, or run `factory worker` in the foreground",
            ));
        }
        let lines_arg = lines.to_string();
        let out = StdCommand::new(journalctl)
            .args([
                "--user",
                "-u",
                SYSTEMD_UNIT,
                "-n",
                lines_arg.as_str(),
                "--no-pager",
            ])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| {
                FactoryError::user(format!(
                    "failed to run journalctl: {e}; run `journalctl --user -u factory-worker.service` manually or use `factory worker` in the foreground"
                ))
            })?;
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        if out.status.success() {
            return Ok(stdout);
        }
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("connect")
            || lower.contains("bus")
            || lower.contains("runtime")
            || lower.contains("session")
        {
            return Err(FactoryError::user(format!(
                "cannot access the user journal: {stderr}; ensure a systemd user session is active (XDG_RUNTIME_DIR/DBUS_SESSION_BUS_ADDRESS), read logs with `journalctl --user -u factory-worker.service`, or run `factory worker` in the foreground"
            )));
        }
        if stdout.trim().is_empty() && stderr.is_empty() {
            return Ok("-- No entries --\n".to_string());
        }
        Err(FactoryError::user(format!(
            "journalctl --user -u factory-worker.service failed: {stderr}; run `factory worker` in the foreground if journald is unavailable"
        )))
    }

    fn ensure_newline(mut text: String) -> String {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text
    }
}

#[cfg(target_os = "macos")]
pub use macos::{
    install, is_installed, logs, plist_contents, restart, start, status, stop, PLIST_TEMPLATE,
};
#[cfg(target_os = "linux")]
pub use linux::{
    install, is_installed, logs, restart, start, status, stop, unit_contents, unit_contents_for,
    SYSTEMD_UNIT,
};

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod unsupported {
    use super::*;
    use crate::error::FactoryError;

    pub fn install() -> Result<PathBuf> {
        Err(FactoryError::user(
            "background service management is supported on macOS (launchd) and Linux (systemd user services); run `factory worker` in the foreground",
        ))
    }

    pub fn start() -> Result<()> {
        Err(FactoryError::user(
            "background service management is unavailable; run `factory worker` in the foreground",
        ))
    }

    pub fn stop() -> Result<()> {
        start()
    }

    pub fn restart() -> Result<()> {
        start()
    }

    pub fn status() -> Result<String> {
        start().map(|_| String::new())
    }

    pub fn is_installed() -> Result<bool> {
        Ok(false)
    }

    pub fn logs(_lines: usize) -> Result<String> {
        start().map(|_| String::new())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub use unsupported::{install, is_installed, logs, restart, start, status, stop};
