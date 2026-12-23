#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

fn write_executable(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).unwrap();
}

fn fake_systemctl(bin: &Path, log: &Path) {
    let script = format!(
        r#"#!/bin/sh
printf 'systemctl %s\n' "$*" >> "{}"
case "$1 $2" in
  "--user show-environment") exit 0 ;;
  "--user status")
    echo "factory-worker.service - Code Factory Worker"
    echo "Active: active (running)"
    exit 0
    ;;
esac
exit 0
"#,
        log.display()
    );
    write_executable(&bin.join("systemctl"), &script);
}

fn fake_journalctl(bin: &Path, log: &Path) {
    let script = format!(
        r#"#!/bin/sh
printf 'journalctl %s\n' "$*" >> "{}"
printf 'journal-line-1\njournal-line-2\n'
"#,
        log.display()
    );
    write_executable(&bin.join("journalctl"), &script);
}

fn factory_cmd(
    home: &Path,
    factory_home: &Path,
    path_env: &str,
    fake_log: &Path,
    args: &[&str],
) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_factory"));
    cmd.args(args)
        .env("HOME", home)
        .env("FACTORY_HOME", factory_home)
        .env("PATH", path_env)
        .env("FAKE_LOG", fake_log)
        .env("TYPESAFE_API_KEY", "super-secret-value")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("FACTORY_SANDBOX");
    cmd
}

fn run_factory(
    home: &Path,
    factory_home: &Path,
    path_env: &str,
    fake_log: &Path,
    args: &[&str],
) -> Output {
    factory_cmd(home, factory_home, path_env, fake_log, args)
        .output()
        .unwrap()
}

fn run_factory_default(
    home: &Path,
    xdg_config_home: Option<&Path>,
    xdg_data_home: Option<&Path>,
    path_env: &str,
    fake_log: &Path,
    args: &[&str],
) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_factory"));
    cmd.args(args)
        .env("HOME", home)
        .env("PATH", path_env)
        .env("FAKE_LOG", fake_log)
        .env_remove("FACTORY_HOME")
        .env_remove("FACTORY_SANDBOX");
    match xdg_config_home {
        Some(dir) => cmd.env("XDG_CONFIG_HOME", dir),
        None => cmd.env_remove("XDG_CONFIG_HOME"),
    };
    match xdg_data_home {
        Some(dir) => cmd.env("XDG_DATA_HOME", dir),
        None => cmd.env_remove("XDG_DATA_HOME"),
    };
    cmd.output().unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

#[test]
fn install_generates_unit_and_reinstalls_without_duplicates() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let factory_home = tmp.path().join("factory-home");
    let bin = tmp.path().join("bin");
    let log = tmp.path().join("calls.log");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&factory_home).unwrap();
    fake_systemctl(&bin, &log);
    fake_journalctl(&bin, &log);
    std::fs::write(
        factory_home.join("config.toml"),
        "[secrets]\ninject = [\"TYPESAFE_API_KEY\"]\n",
    )
    .unwrap();
    let path_env = format!("{}:/usr/bin:/bin", bin.display());

    let out = run_factory(
        &home,
        &factory_home,
        &path_env,
        &log,
        &["service", "install"],
    );
    assert!(out.status.success(), "install failed: {}", stderr(&out));
    assert!(stdout(&out).contains("systemd user service"), "{}", stdout(&out));

    let unit_dir = home.join(".config/systemd/user");
    let unit_path = unit_dir.join("factory-worker.service");
    assert!(unit_path.exists(), "unit missing at {}", unit_path.display());
    let unit = std::fs::read_to_string(&unit_path).unwrap();
    assert!(unit.contains("ExecStart="), "{unit}");
    assert!(unit.contains(" worker\n"), "{unit}");
    assert!(
        unit.contains(&format!("FACTORY_HOME={}", factory_home.display())),
        "{unit}"
    );
    assert!(unit.contains("Environment=\"PATH="), "{unit}");
    assert!(unit.contains("Restart=on-failure"), "{unit}");
    assert!(unit.contains("RestartSec=5"), "{unit}");
    assert!(unit.contains("KillMode=control-group"), "{unit}");
    assert!(unit.contains("StandardOutput=journal"), "{unit}");
    assert!(unit.contains("StandardError=journal"), "{unit}");
    assert!(unit.contains("WantedBy=default.target"), "{unit}");
    // Never write secret names/values into the generated unit.
    assert!(!unit.contains("TYPESAFE_API_KEY"), "{unit}");
    assert!(!unit.contains("super-secret-value"), "{unit}");

    let calls = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = calls.lines().collect();
    let reload = lines
        .iter()
        .position(|l| *l == "systemctl --user daemon-reload")
        .expect("daemon-reload missing");
    let enable = lines
        .iter()
        .position(|l| *l == "systemctl --user enable factory-worker.service")
        .expect("enable missing");
    let restart = lines
        .iter()
        .position(|l| *l == "systemctl --user restart factory-worker.service")
        .expect("restart missing");
    assert!(reload < enable && enable < restart, "{lines:?}");

    // Reinstall with changed configuration (different FACTORY_HOME) applies
    // the new definition and keeps exactly one unit file.
    let other_home = tmp.path().join("other-factory-home");
    std::fs::create_dir_all(&other_home).unwrap();
    let out = run_factory(
        &home,
        &other_home,
        &path_env,
        &log,
        &["service", "install"],
    );
    assert!(out.status.success(), "reinstall failed: {}", stderr(&out));
    let unit = std::fs::read_to_string(&unit_path).unwrap();
    assert!(unit.contains(&format!("FACTORY_HOME={}", other_home.display())));
    assert!(!unit.contains(&format!("FACTORY_HOME={}", factory_home.display())));
    let entries: Vec<_> = std::fs::read_dir(&unit_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(entries, vec!["factory-worker.service".to_string()]);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        calls
            .lines()
            .filter(|l| *l == "systemctl --user restart factory-worker.service")
            .count(),
        2
    );

    // Lifecycle commands invoke the corresponding systemctl --user actions.
    for action in ["start", "stop", "restart"] {
        let out = run_factory(
            &home,
            &other_home,
            &path_env,
            &log,
            &["service", action],
        );
        assert!(out.status.success(), "{action} failed: {}", stderr(&out));
        let calls = std::fs::read_to_string(&log).unwrap();
        assert!(
            calls
                .lines()
                .any(|l| l == format!("systemctl --user {action} factory-worker.service")),
            "missing {action} call: {calls}"
        );
    }
    let out = run_factory(&home, &other_home, &path_env, &log, &["service", "status"]);
    assert!(out.status.success(), "status failed: {}", stderr(&out));
    assert!(stdout(&out).contains("factory-worker.service"));

    // Logs default to 40 journal lines and honor --lines N.
    std::fs::write(&log, "").unwrap();
    let out = run_factory(&home, &other_home, &path_env, &log, &["service", "logs"]);
    assert!(out.status.success(), "logs failed: {}", stderr(&out));
    assert!(stdout(&out).contains("journal-line-1"));
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        calls
            .lines()
            .any(|l| l == "journalctl --user -u factory-worker.service -n 40 --no-pager"),
        "{calls}"
    );

    std::fs::write(&log, "").unwrap();
    let out = run_factory(
        &home,
        &other_home,
        &path_env,
        &log,
        &["service", "logs", "--lines", "7"],
    );
    assert!(out.status.success(), "logs --lines failed: {}", stderr(&out));
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        calls
            .lines()
            .any(|l| l == "journalctl --user -u factory-worker.service -n 7 --no-pager"),
        "{calls}"
    );

    // CLI descriptions are Linux/systemd-specific.
    let out = run_factory(&home, &other_home, &path_env, &log, &["service", "--help"]);
    assert!(out.status.success());
    let help = stdout(&out);
    assert!(help.contains("systemd user service"), "{help}");
    assert!(!help.contains("LaunchAgent"), "{help}");
}

#[test]
fn install_default_home_and_xdg_config_home_placement() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    let log = tmp.path().join("calls.log");
    fake_systemctl(&bin, &log);
    let path_env = format!("{}:/usr/bin:/bin", bin.display());

    // Default storage: ~/.factory, ignoring XDG_DATA_HOME.
    let home = tmp.path().join("home-default");
    let xdg_data = tmp.path().join("xdg-data-unused");
    std::fs::create_dir_all(&home).unwrap();
    let out = run_factory_default(
        &home,
        None,
        Some(&xdg_data),
        &path_env,
        &log,
        &["service", "install"],
    );
    assert!(out.status.success(), "install failed: {}", stderr(&out));
    let default_root = home.join(".factory");
    // The fake systemctl never starts the worker that opens factory.db.
    assert!(default_root.join("worktrees").is_dir());
    assert!(default_root.join("logs/tasks").is_dir());
    assert!(!xdg_data.exists());
    assert!(!home.join(".local/share/factory").exists());
    let unit_path = home.join(".config/systemd/user/factory-worker.service");
    let unit = std::fs::read_to_string(&unit_path).unwrap();
    assert!(
        unit.contains(&format!("FACTORY_HOME={}", default_root.display())),
        "{unit}"
    );
    assert!(
        unit.contains(&format!(
            "Environment=\"HOME={}\"",
            home.display()
        )),
        "{unit}"
    );

    // XDG_CONFIG_HOME changes only unit placement, not storage root.
    let home2 = tmp.path().join("home-xdg-config");
    let xdg_config = tmp.path().join("xdg-config");
    let xdg_data2 = tmp.path().join("xdg-data-unused-2");
    std::fs::create_dir_all(&home2).unwrap();
    let out = run_factory_default(
        &home2,
        Some(&xdg_config),
        Some(&xdg_data2),
        &path_env,
        &log,
        &["service", "install"],
    );
    assert!(out.status.success(), "install failed: {}", stderr(&out));
    let unit_path = xdg_config.join("systemd/user/factory-worker.service");
    assert!(unit_path.exists(), "unit missing at {}", unit_path.display());
    assert!(!home2.join(".config/systemd/user/factory-worker.service").exists());
    let unit = std::fs::read_to_string(&unit_path).unwrap();
    assert!(
        unit.contains(&format!("FACTORY_HOME={}", home2.join(".factory").display())),
        "{unit}"
    );
    assert!(home2.join(".factory/worktrees").is_dir());
    assert!(home2.join(".factory/logs/tasks").is_dir());
    assert!(!xdg_data2.exists());
}

#[test]
fn ordinary_startup_does_not_rewrite_existing_service_definition() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let bin = tmp.path().join("bin");
    let log = tmp.path().join("calls.log");
    std::fs::create_dir_all(&home).unwrap();
    fake_systemctl(&bin, &log);
    let path_env = format!("{}:/usr/bin:/bin", bin.display());
    let unit_dir = home.join(".config/systemd/user");
    std::fs::create_dir_all(&unit_dir).unwrap();
    let unit_path = unit_dir.join("factory-worker.service");
    let legacy_unit = "[Service]\nEnvironment=\"FACTORY_HOME=/legacy/home\"\n";
    std::fs::write(&unit_path, legacy_unit).unwrap();
    let legacy_root = home.join(".local/share/factory");
    std::fs::create_dir_all(&legacy_root).unwrap();
    std::fs::write(legacy_root.join("config.toml"), "[secrets]\ninject = []\n").unwrap();

    let out = run_factory_default(
        &home,
        None,
        None,
        &path_env,
        &log,
        &["projects"],
    );
    assert!(out.status.success(), "projects failed: {}", stderr(&out));
    assert_eq!(std::fs::read_to_string(&unit_path).unwrap(), legacy_unit);
    assert!(home.join(".factory/factory.db").exists());
    assert_eq!(
        std::fs::read_to_string(legacy_root.join("config.toml")).unwrap(),
        "[secrets]\ninject = []\n"
    );
    assert!(!legacy_root.join("factory.db").exists());
}

#[test]
fn missing_systemctl_and_inaccessible_user_manager_are_diagnosed() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let factory_home = tmp.path().join("factory-home");
    let empty_bin = tmp.path().join("empty-bin");
    let log = tmp.path().join("calls.log");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&factory_home).unwrap();
    std::fs::create_dir_all(&empty_bin).unwrap();

    let out = run_factory(
        &home,
        &factory_home,
        &empty_bin.display().to_string(),
        &log,
        &["service", "install"],
    );
    assert_eq!(out.status.code(), Some(2));
    let err = stderr(&out);
    assert!(err.contains("systemctl"), "{err}");
    assert!(err.contains("factory worker"), "{err}");
    assert!(!home.join(".config/systemd/user/factory-worker.service").exists());

    // Systemctl present but user manager unreachable: actionable error, no
    // unit written and no daemon fallback.
    let bad_bin = tmp.path().join("bad-bin");
    let script = format!(
        r#"#!/bin/sh
printf 'systemctl %s\n' "$*" >> "{}"
echo "Failed to connect to bus: No such file or directory" >&2
exit 1
"#,
        log.display()
    );
    write_executable(&bad_bin.join("systemctl"), &script);
    let path_env = format!("{}:/usr/bin:/bin", bad_bin.display());
    let out = run_factory(
        &home,
        &factory_home,
        &path_env,
        &log,
        &["service", "install"],
    );
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("systemd user manager"), "{err}");
    assert!(err.contains("factory worker"), "{err}");
    assert!(err.contains("Failed to connect to bus"), "{err}");
    assert!(!home.join(".config/systemd/user/factory-worker.service").exists());
}

#[test]
fn missing_installed_service_and_missing_journalctl_are_diagnosed() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let factory_home = tmp.path().join("factory-home");
    let bin = tmp.path().join("bin");
    let log = tmp.path().join("calls.log");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&factory_home).unwrap();
    fake_systemctl(&bin, &log);
    let path_env = format!("{}:/usr/bin:/bin", bin.display());

    let out = run_factory(&home, &factory_home, &path_env, &log, &["service", "status"]);
    assert_eq!(out.status.code(), Some(2));
    let err = stderr(&out);
    assert!(err.contains("not installed"), "{err}");
    assert!(err.contains("factory service install"), "{err}");

    for action in ["start", "stop", "restart"] {
        let out = run_factory(&home, &factory_home, &path_env, &log, &["service", action]);
        assert_eq!(out.status.code(), Some(2), "{action}: {}", stderr(&out));
        assert!(stderr(&out).contains("factory service install"));
    }

    // Install, then remove journalctl from PATH: logs must explain the fix.
    let out = run_factory(&home, &factory_home, &path_env, &log, &["service", "install"]);
    assert!(out.status.success(), "{}", stderr(&out));
    std::fs::remove_file(bin.join("journalctl")).ok();
    let only_bin = bin.display().to_string();
    let out = run_factory(&home, &factory_home, &only_bin, &log, &["service", "logs"]);
    assert_eq!(out.status.code(), Some(2));
    let err = stderr(&out);
    assert!(err.contains("journalctl"), "{err}");
    assert!(err.contains("factory worker"), "{err}");
}

#[test]
fn foreground_worker_runs_without_systemd_user_manager() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let factory_home = tmp.path().join("factory-home");
    let empty_bin = tmp.path().join("empty-bin");
    let log = tmp.path().join("calls.log");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&factory_home).unwrap();
    std::fs::create_dir_all(&empty_bin).unwrap();

    let mut child = factory_cmd(
        &home,
        &factory_home,
        &empty_bin.display().to_string(),
        &log,
        &["worker", "--poll-seconds", "1"],
    )
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .spawn()
    .unwrap();
    for _ in 0..40 {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("foreground worker exited early with {status}");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    child.kill().unwrap();
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("worker started"), "worker stderr: {err}");
}

#[test]
fn unit_contents_escape_paths_and_never_include_environment_secrets() {
    let unit = factory::service::unit_contents_for(
        Path::new("/opt/Code Factory/bin/factory"),
        Path::new("/home/user/Library 100%/factory"),
        "/home/user/.cargo/bin:/usr/bin",
        1000,
    );
    assert!(unit.contains("ExecStart=\"/opt/Code Factory/bin/factory\" worker"), "{unit}");
    assert!(unit.contains("FACTORY_HOME=/home/user/Library 100%%/factory"), "{unit}");
    assert!(unit.contains("DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus"), "{unit}");
    assert!(unit.contains("Restart=on-failure"), "{unit}");
    assert!(unit.contains("WantedBy=default.target"), "{unit}");
}
