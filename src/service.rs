use std::path::PathBuf;

use crate::error::{FactoryError, Result};
use crate::paths;

/// macOS launchd LaunchAgent management for the background worker (R6).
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
        if path.is_empty() { String::new() } else { format!(":{path}") },
        dirs::home_dir()
            .map(|h| format!(":{}", h.join(".local/bin").display()))
            .unwrap_or_default()
    );
    Ok(PLIST_TEMPLATE
        .replace("{label}", paths::LAUNCHD_LABEL)
        .replace("{executable}", &exe.display().to_string())
        .replace("{log_out}", &logs.join("worker.log").display().to_string())
        .replace("{log_err}", &logs.join("worker.err.log").display().to_string())
        .replace("{path}", &augmented)
        .replace("{home}", &home.display().to_string()))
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
    run_launchctl(&["bootout", &target()])?;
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

fn uid() -> u32 {
    // Safe fallback to getuid via std (no libc needed for this).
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
