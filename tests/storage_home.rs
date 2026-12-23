#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_repo(root: &Path, name: &str) -> PathBuf {
    let repo = root.join(name);
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), "base\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base"]);
    repo
}

fn run_factory(
    home: &Path,
    factory_home: Option<&Path>,
    xdg_data_home: Option<&Path>,
    cwd: &Path,
    args: &[&str],
) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_factory"));
    cmd.args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env_remove("FACTORY_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("FACTORY_SANDBOX");
    if let Some(dir) = factory_home {
        cmd.env("FACTORY_HOME", dir);
    }
    if let Some(dir) = xdg_data_home {
        cmd.env("XDG_DATA_HOME", dir);
    }
    cmd.output().unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

#[cfg(target_os = "macos")]
fn legacy_root(home: &Path) -> PathBuf {
    home.join("Library/Application Support/factory")
}

#[cfg(target_os = "linux")]
fn legacy_root(home: &Path) -> PathBuf {
    home.join(".local/share/factory")
}

#[test]
fn fresh_install_uses_dot_factory_default_and_config_path() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = init_repo(tmp.path(), "fresh-repo");
    assert!(!home.join(".factory").exists());

    let out = run_factory(&home, None, None, &repo, &["projects"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let root = home.join(".factory");
    assert!(root.join("factory.db").exists());
    assert!(root.join("worktrees").is_dir());
    assert!(root.join("logs/tasks").is_dir());
    assert!(!legacy_root(&home).exists());

    let out = run_factory(&home, None, None, &repo, &["init"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(repo.join(".factory/config.toml").is_file());

    let out = run_factory(&home, None, None, &repo, &["projects"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("fresh-repo"), "{}", stdout(&out));

    let out = run_factory(&home, None, None, &repo, &["secrets", "list"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let expected = format!(
        "no secrets configured in {}",
        root.join("config.toml").display()
    );
    assert!(stdout(&out).contains(&expected), "{}", stdout(&out));
    assert!(!legacy_root(&home).exists());
}

#[test]
fn custom_factory_home_is_authoritative_for_storage_and_config() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let home_root = home.join(".factory");
    std::fs::create_dir_all(&home_root).unwrap();
    let home_config = "[worker]\nmax_concurrent_tasks = 2\n";
    std::fs::write(home_root.join("config.toml"), home_config).unwrap();

    let custom = tmp.path().join("custom-factory");
    std::fs::create_dir_all(&custom).unwrap();
    let custom_config = "[worker]\nmax_concurrent_tasks = 0\n";
    std::fs::write(custom.join("config.toml"), custom_config).unwrap();

    let xdg = tmp.path().join("xdg-data-unused");
    let out = run_factory(
        &home,
        Some(&custom),
        Some(&xdg),
        &home,
        &["worker", "--poll-seconds", "1"],
    );
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains(&custom.join("config.toml").display().to_string()), "{err}");
    assert!(err.contains("worker.max_concurrent_tasks"), "{err}");

    assert!(custom.join("factory.db").exists());
    assert!(custom.join("worktrees").is_dir());
    assert!(custom.join("logs/tasks").is_dir());
    assert!(!xdg.exists());
    assert!(!home_root.join("factory.db").exists());
    assert!(!home_root.join("worktrees").exists());
    assert!(!home_root.join("logs").exists());
    assert_eq!(
        std::fs::read_to_string(home_root.join("config.toml")).unwrap(),
        home_config
    );
    assert_eq!(
        std::fs::read_to_string(custom.join("config.toml")).unwrap(),
        custom_config
    );
}

#[test]
fn legacy_home_is_not_discovered_or_migrated_and_override_remains_authoritative() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let legacy = legacy_root(&home);
    std::fs::create_dir_all(legacy.join("worktrees")).unwrap();
    let legacy_config = "[secrets]\ninject = [\"LEGACY_ONLY\"]\n";
    std::fs::write(legacy.join("config.toml"), legacy_config).unwrap();
    std::fs::write(legacy.join("worktrees/legacy-sentinel"), b"legacy").unwrap();
    let repo_legacy = init_repo(tmp.path(), "legacy-project");
    let repo_default = init_repo(tmp.path(), "default-project");

    let out = run_factory(&home, Some(&legacy), None, &repo_legacy, &["init"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(legacy.join("factory.db").exists());
    let legacy_db_before = std::fs::read(legacy.join("factory.db")).unwrap();
    let legacy_config_before = std::fs::read(legacy.join("config.toml")).unwrap();
    let legacy_sentinel_before =
        std::fs::read(legacy.join("worktrees/legacy-sentinel")).unwrap();
    assert!(!home.join(".factory").exists());

    // The default ignores both legacy platform paths and XDG_DATA_HOME.
    let xdg_legacy = home.join(".local/share");
    let out = run_factory(&home, None, Some(&xdg_legacy), &repo_legacy, &["projects"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!stdout(&out).contains("legacy-project"), "{}", stdout(&out));
    let default_root = home.join(".factory");
    assert!(default_root.join("factory.db").exists());
    assert!(default_root.join("worktrees").is_dir());
    assert!(default_root.join("logs/tasks").is_dir());
    assert_eq!(
        std::fs::read(legacy.join("factory.db")).unwrap(),
        legacy_db_before
    );
    assert_eq!(
        std::fs::read(legacy.join("config.toml")).unwrap(),
        legacy_config_before
    );
    assert_eq!(
        std::fs::read(legacy.join("worktrees/legacy-sentinel")).unwrap(),
        legacy_sentinel_before
    );

    // Populate distinct state in the default root.
    let out = run_factory(&home, None, Some(&xdg_legacy), &repo_default, &["init"]);
    assert!(out.status.success(), "{}", stderr(&out));

    // Default root remains authoritative and shows only its own project.
    let out = run_factory(&home, None, Some(&xdg_legacy), &repo_legacy, &["projects"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("default-project"), "{}", stdout(&out));
    assert!(!stdout(&out).contains("legacy-project"), "{}", stdout(&out));

    // Explicit FACTORY_HOME still makes the legacy root accessible.
    let out = run_factory(&home, Some(&legacy), None, &repo_legacy, &["projects"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("legacy-project"), "{}", stdout(&out));
    assert!(!stdout(&out).contains("default-project"), "{}", stdout(&out));
    assert_eq!(
        std::fs::read_to_string(legacy.join("config.toml")).unwrap(),
        legacy_config
    );
}

#[test]
fn project_config_and_global_config_are_isolated() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let global_root = home.join(".factory");
    std::fs::create_dir_all(&global_root).unwrap();
    let global_config = "[worker]\nmax_concurrent_tasks = 0\n";
    std::fs::write(global_root.join("config.toml"), global_config).unwrap();

    let repo = init_repo(tmp.path(), "local-config");
    std::fs::create_dir_all(repo.join(".factory")).unwrap();
    let project_config = "[project]\nname = \"local-config\"\nbase_branch = \"trunk\"\n\n[executor]\ncommand = \"true\"\n";
    std::fs::write(repo.join(".factory/config.toml"), project_config).unwrap();

    let out = run_factory(&home, None, None, &repo, &["init"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("registered project 'local-config'"), "{}", stdout(&out));
    assert!(stdout(&out).contains("base branch: trunk"), "{}", stdout(&out));
    assert!(stdout(&out).contains("existing .factory/config.toml preserved"), "{}", stdout(&out));
    assert_eq!(
        std::fs::read_to_string(repo.join(".factory/config.toml")).unwrap(),
        project_config
    );
    assert_eq!(
        std::fs::read_to_string(global_root.join("config.toml")).unwrap(),
        global_config
    );
    assert!(global_root.join("factory.db").exists());

    // The machine config is loaded from ~/.factory, not the repository.
    let out = run_factory(&home, None, None, &repo, &["worker", "--poll-seconds", "1"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains(&global_root.join("config.toml").display().to_string()), "{err}");
    assert!(err.contains("worker.max_concurrent_tasks"), "{err}");
    assert_eq!(
        std::fs::read_to_string(repo.join(".factory/config.toml")).unwrap(),
        project_config
    );
    assert_eq!(
        std::fs::read_to_string(global_root.join("config.toml")).unwrap(),
        global_config
    );
}
