#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

static SYSTEMD_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn require_linux_integrations() -> bool {
    std::env::var("FACTORY_REQUIRE_LINUX_INTEGRATIONS")
        .map(|value| matches!(value.as_str(), "1" | "true" | "TRUE" | "yes"))
        .unwrap_or(false)
}

fn handle_unavailable_prerequisite(detail: &str) {
    if require_linux_integrations() {
        panic!(
            "required systemd user service integration prerequisite unavailable: {detail}. \
             Provision a systemd user manager for the current user (enable lingering and \
             start user@<uid>.service), export XDG_RUNTIME_DIR and DBUS_SESSION_BUS_ADDRESS, \
             or unset FACTORY_REQUIRE_LINUX_INTEGRATIONS to allow an explicit local skip."
        );
    }
    eprintln!("SKIP (prerequisite unavailable): {detail}");
}

fn factory(factory_home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_factory"))
        .args(args)
        .env("FACTORY_HOME", factory_home)
        .output()
        .unwrap()
}

fn write_executable(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}\n{}",
        args,
        stdout(&out),
        stderr(&out)
    );
}

fn process_alive(pid: i32) -> bool {
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        if let Some(pos) = stat.rfind(") ") {
            if stat[pos + 2..].chars().next() == Some('Z') {
                return false;
            }
        }
    }
    true
}

fn require_systemd_manager() -> bool {
    if std::env::var_os("FACTORY_TEST_FORCE_SYSTEMD_UNAVAILABLE").is_some() {
        handle_unavailable_prerequisite(
            "systemd user manager unavailable: forced for regression test",
        );
        return false;
    }
    match systemctl_output(&["show-environment"]) {
        Some(out) if out.status.success() => true,
        Some(out) => {
            handle_unavailable_prerequisite(&format!(
                "systemd user manager not accessible: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
            false
        }
        None => {
            handle_unavailable_prerequisite("systemctl is not installed");
            false
        }
    }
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
    let _guard = SYSTEMD_TEST_LOCK.blocking_lock();
    if !require_systemd_manager() {
        return;
    }
    let unit = unit_path();
    if unit.exists() {
        handle_unavailable_prerequisite(&format!(
            "refusing to overwrite existing unit at {}",
            unit.display()
        ));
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
    println!("completed real systemd service lifecycle");
}

#[tokio::test]
#[ignore = "requires a real systemd user manager; runs a task and stops the worker"]
async fn real_systemd_worker_cancellation_terminates_validation_descendants() {
    use factory::storage::{NewTask, Store};

    let _guard = SYSTEMD_TEST_LOCK.lock().await;
    if !require_systemd_manager() {
        return;
    }
    let unit = unit_path();
    if unit.exists() {
        handle_unavailable_prerequisite(&format!(
            "refusing to overwrite existing unit at {}",
            unit.display()
        ));
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), "base\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base"]);

    let factory_home = tmp.path().join("factory-home");
    std::fs::create_dir_all(&factory_home).unwrap();
    let script = tmp.path().join("systemd-agent.sh");
    write_executable(
        &script,
        r#"#!/bin/sh
while IFS= read -r _line; do :; done
printf 'implemented\n' > made.txt
"#,
    );
    let leader_pid_path = tmp.path().join("leader.pid");
    let child_pid_path = tmp.path().join("child.pid");
    let validation = format!(
        "echo $$ > {}; (trap '' TERM; sleep 30) & echo $! > {}; exit 0",
        factory::executor::shell_quote(&leader_pid_path.to_string_lossy()),
        factory::executor::shell_quote(&child_pid_path.to_string_lossy()),
    );
    let config = format!(
        r#"
[project]
name = "p"
base_branch = "main"

[executor]
command = {}
timeout_seconds = 30
max_attempts = 1

[validation]
commands = [{:?}]
timeout_seconds = 60

[permissions]
allow = ["file_write", "network"]
"#,
        format!(
            "{:?}",
            factory::executor::shell_quote(&script.to_string_lossy())
        ),
        validation
    );
    std::fs::create_dir_all(repo.join(".factory")).unwrap();
    std::fs::write(repo.join(".factory").join("config.toml"), config).unwrap();

    let store = Store::open(&factory_home.join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(tmp.path().join("absent-machine.toml"));
    store
        .register_project("p", &repo.to_string_lossy(), "p", "main")
        .await
        .unwrap();
    store
        .insert_task(&NewTask {
            id: "TASK-SYSTEMD-CANCEL".into(),
            project_id: "p".into(),
            title: "Cancel".into(),
            specification: "# Spec\nCancel.\n".into(),
        })
        .await
        .unwrap();

    let _cleanup = Cleanup { unit: unit.clone() };
    let install = factory(&factory_home, &["service", "install"]);
    assert!(install.status.success(), "install failed: {}", stderr(&install));

    let started = Instant::now();
    let leader_pid = loop {
        if let Ok(text) = std::fs::read_to_string(&leader_pid_path) {
            if let Ok(pid) = text.trim().parse::<i32>() {
                break pid;
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "validation leader did not start under the systemd worker"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let child_pid = loop {
        if let Ok(text) = std::fs::read_to_string(&child_pid_path) {
            if let Ok(pid) = text.trim().parse::<i32>() {
                break pid;
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "validation descendant did not start under the systemd worker"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let leader_deadline = Instant::now() + Duration::from_secs(10);
    while process_alive(leader_pid) {
        assert!(
            Instant::now() < leader_deadline,
            "validation leader {leader_pid} did not exit"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        process_alive(child_pid),
        "validation descendant {child_pid} exited before cancellation"
    );

    let stop_started = Instant::now();
    let stop = factory(&factory_home, &["service", "stop"]);
    assert!(stop.status.success(), "stop failed: {}", stderr(&stop));
    assert!(
        stop_started.elapsed() < Duration::from_secs(5),
        "managed worker stop took {:?}; validation descendants were not cleaned up promptly",
        stop_started.elapsed()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while process_alive(child_pid) {
        assert!(
            Instant::now() < deadline,
            "validation descendant {child_pid} survived managed worker cancellation"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    println!("completed real systemd validation cancellation");
}

fn spawn_systemd_test(required: bool) -> Output {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.args([
        "--ignored",
        "--exact",
        "real_systemd_user_service_install_lifecycle",
        "--nocapture",
    ])
    .env("FACTORY_TEST_FORCE_SYSTEMD_UNAVAILABLE", "1");
    if required {
        cmd.env("FACTORY_REQUIRE_LINUX_INTEGRATIONS", "1");
    } else {
        cmd.env_remove("FACTORY_REQUIRE_LINUX_INTEGRATIONS");
    }
    cmd.output().unwrap()
}

#[test]
fn systemd_integration_required_mode_fails_and_local_mode_skips_explicitly() {
    let required = spawn_systemd_test(true);
    assert!(
        !required.status.success(),
        "required mode must fail when the systemd user manager is unavailable:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&required.stdout),
        String::from_utf8_lossy(&required.stderr)
    );
    let required_stderr = String::from_utf8_lossy(&required.stderr);
    assert!(
        required_stderr.contains("required systemd user service integration prerequisite unavailable"),
        "diagnostic:\n{required_stderr}"
    );
    assert!(
        required_stderr.contains("XDG_RUNTIME_DIR")
            && required_stderr.contains("DBUS_SESSION_BUS_ADDRESS"),
        "diagnostic:\n{required_stderr}"
    );

    let local = spawn_systemd_test(false);
    assert!(
        local.status.success(),
        "local mode must keep an explicit skip:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&local.stdout),
        String::from_utf8_lossy(&local.stderr)
    );
    let local_stderr = String::from_utf8_lossy(&local.stderr);
    assert!(
        local_stderr.contains("SKIP (prerequisite unavailable)")
            && local_stderr.contains("systemd user manager unavailable"),
        "skip diagnostic:\n{local_stderr}"
    );
}
