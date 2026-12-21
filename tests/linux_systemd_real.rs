#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

fn factory(factory_home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_factory"))
        .args(args)
        .env("FACTORY_HOME", factory_home)
        .output()
        .unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

fn unit_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg)
                .join("systemd")
                .join("user")
                .join("factory-worker.service");
        }
    }
    let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap();
    PathBuf::from(home)
        .join(".config")
        .join("systemd")
        .join("user")
        .join("factory-worker.service")
}

fn systemctl_output(args: &[&str]) -> Option<Output> {
    Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .ok()
}

fn wait_for<F: Fn() -> bool>(timeout: Duration, f: F) -> bool {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    f()
}

struct Cleanup {
    unit: PathBuf,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = systemctl_output(&["stop", "factory-worker.service"]);
        let _ = systemctl_output(&["disable", "factory-worker.service"]);
        let _ = std::fs::remove_file(&self.unit);
        let _ = systemctl_output(&["daemon-reload"]);
    }
}

/// Runs the real systemd user service lifecycle when a systemd user manager
/// is available. Invoked explicitly via `cargo test --test
/// linux_systemd_real -- --ignored`. When the prerequisite is unavailable
/// the test prints an explicit SKIP diagnostic instead of claiming success.
#[test]
#[ignore = "requires a real systemd user manager; starts factory-worker.service"]
fn real_systemd_user_service_install_lifecycle() {
    let probe = systemctl_output(&["show-environment"]);
    match probe {
        Some(out) if out.status.success() => {}
        Some(out) => {
            eprintln!(
                "SKIP (prerequisite unavailable): systemd user manager not accessible: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            return;
        }
        None => {
            eprintln!("SKIP (prerequisite unavailable): systemctl is not installed");
            return;
        }
    }
    let unit = unit_path();
    if unit.exists() {
        eprintln!(
            "SKIP: refusing to overwrite existing unit at {}",
            unit.display()
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let factory_home = tmp.path().join("factory-home");
    std::fs::create_dir_all(&factory_home).unwrap();
    let _cleanup = Cleanup { unit: unit.clone() };

    let out = factory(&factory_home, &["service", "install"]);
    assert!(out.status.success(), "install failed: {}", stderr(&out));
    assert!(unit.exists(), "unit not created at {}", unit.display());
    let unit_text = std::fs::read_to_string(&unit).unwrap();
    assert!(unit_text.contains("Restart=on-failure"));
    assert!(unit_text.contains("StandardOutput=journal"));
    assert!(unit_text.contains(&format!("FACTORY_HOME={}", factory_home.display())));

    assert!(
        wait_for(Duration::from_secs(10), || {
            systemctl_output(&["is-active", "factory-worker.service"])
                .map(|o| stdout(&o).trim() == "active")
                .unwrap_or(false)
        }),
        "service did not become active"
    );
    let status = factory(&factory_home, &["service", "status"]);
    assert!(status.status.success(), "status failed: {}", stderr(&status));
    assert!(stdout(&status).contains("factory-worker.service"));

    let logs_ok = wait_for(Duration::from_secs(10), || {
        let logs = factory(&factory_home, &["service", "logs", "--lines", "50"]);
        logs.status.success() && stdout(&logs).contains("worker started")
    });
    if !logs_ok {
        let logs = factory(&factory_home, &["service", "logs", "--lines", "50"]);
        panic!(
            "journal logs missing worker start: stdout={} stderr={}",
            stdout(&logs),
            stderr(&logs)
        );
    }

    let stop = factory(&factory_home, &["service", "stop"]);
    assert!(stop.status.success(), "stop failed: {}", stderr(&stop));
    assert!(
        wait_for(Duration::from_secs(10), || {
            systemctl_output(&["is-active", "factory-worker.service"])
                .map(|o| stdout(&o).trim() != "active")
                .unwrap_or(true)
        }),
        "service still active after stop"
    );
    std::thread::sleep(Duration::from_millis(1500));
    let still_stopped = systemctl_output(&["is-active", "factory-worker.service"])
        .map(|o| stdout(&o).trim() != "active")
        .unwrap_or(true);
    assert!(still_stopped, "explicit stop must keep the worker stopped");

    let start = factory(&factory_home, &["service", "start"]);
    assert!(start.status.success(), "start failed: {}", stderr(&start));
    assert!(
        wait_for(Duration::from_secs(10), || {
            systemctl_output(&["is-active", "factory-worker.service"])
                .map(|o| stdout(&o).trim() == "active")
                .unwrap_or(false)
        }),
        "service did not restart"
    );
    let restart = factory(&factory_home, &["service", "restart"]);
    assert!(restart.status.success(), "restart failed: {}", stderr(&restart));
    assert!(
        wait_for(Duration::from_secs(10), || {
            systemctl_output(&["is-active", "factory-worker.service"])
                .map(|o| stdout(&o).trim() == "active")
                .unwrap_or(false)
        }),
        "service not active after restart"
    );
}
