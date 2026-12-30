//! CLI integration coverage: generated default configuration, OMP/Jevstice
//! tool allowlist, configuration validation, and execution history exposure.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use factory::config::{ProjectConfig, SessionMode};
use factory::executor::{ExecutionRequest, SessionRequest};
use factory::projects::Projects;
use factory::secrets::MachineConfig;
use factory::storage::{NewAttempt, Store, TaskEvidence};
use factory::task::{Stage, TaskState};
use factory::validation::{ValidationReport, ValidationResult, ValidationVerdict};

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

fn init_repo(root: &Path) -> std::path::PathBuf {
    let repo = root.join("demo-repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), "base\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base"]);
    repo
}

fn factory(home: &Path, cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_factory"))
        .current_dir(cwd)
        .env("FACTORY_HOME", home)
        .args(args)
        .output()
        .unwrap()
}

fn write_config(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

fn json_row<'a>(items: &'a [serde_json::Value], id: &str) -> &'a serde_json::Value {
    items
        .iter()
        .find(|item| item["id"].as_str() == Some(id))
        .unwrap_or_else(|| panic!("missing {id} in {items:?}"))
}

#[test]
fn ac19_init_generates_agreed_defaults_and_never_rewrites_existing_config() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = init_repo(tmp.path());

    let out = factory(&home, &repo, &["init"]);
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let config_path = repo.join(".factory").join("config.toml");
    let generated = std::fs::read_to_string(&config_path).unwrap();
    let parsed = ProjectConfig::load(&repo).unwrap();
    assert_eq!(parsed.project.base_branch, "main");
    assert!(parsed.executor.is_none());
    assert_eq!(parsed.project.default_executor.as_deref(), Some("local"));
    let executor = &parsed.executors["local"];
    assert_eq!(executor.timeout_seconds, 28_800);
    assert_eq!(executor.max_attempts, 10);
    assert_eq!(executor.session.mode, SessionMode::Persistent);
    assert!(executor.command.starts_with("omp --print"));
    assert!(executor.command.contains("--mode=json"));
    assert!(executor.command.contains("--model=local-llm/qfn3.8"));
    assert!(executor.command.contains("--no-extensions"));
    assert!(executor.command.contains("-e \"$HOME/.omp/jevstice\""));
    assert!(executor.command.contains("--no-lsp"));
    let command = &executor.command;
    assert_eq!(command.matches("--append-system-prompt=").count(), 1);
    let (_, rest) = command
        .split_once("--append-system-prompt='")
        .expect("Jevstice workflow prompt");
    let (prompt, _) = rest.split_once("' --tools=").expect("quoted prompt");
    assert!(prompt.contains("Before editing, call jev_requirements"));
    assert!(prompt.contains("Call jev_* tools directly as native OMP tools"));
    assert!(!prompt.contains("eval"));
    assert!(prompt.contains("if an actual invocation confirms it"));
    assert!(prompt.contains("Before finishing, call jev_review and jev_acceptance"));
    assert!(prompt.contains("Continue working if checks are unavailable."));
    assert_eq!(parsed.validation.commands, Vec::<String>::new());
    assert_eq!(parsed.validation.timeout_seconds, 3_600);
    assert_eq!(
        parsed.permissions.as_ref().unwrap().allow,
        vec!["file_write", "network"]
    );
    assert_eq!(
        parsed.logging.format,
        factory::config::LoggingFormat::OmpJson
    );
    assert!(parsed.logging.thoughts);
    assert!(parsed.logging.tools);
    assert!(parsed.logging.tool_results);
    assert!(parsed.logging.validation);
    assert_eq!(
        executor.session.resume_args(),
        r#"--resume="$FACTORY_SESSION_PATH""#
    );

    // Only file operations and native Jevstice tools are allowed.
    let tools_arg = executor
        .command
        .split("--tools=")
        .nth(1)
        .expect("--tools argument")
        .split_whitespace()
        .next()
        .unwrap();
    let tools: Vec<&str> = tools_arg.split(',').collect();
    let expected = [
        "read",
        "write",
        "edit",
        "grep",
        "glob",
        "jev_triage",
        "jev_search_relevance",
        "jev_fact_check",
        "jev_requirements",
        "jev_plan_review",
        "jev_consult",
        "jev_context",
        "jev_course_check",
        "jev_acceptance",
        "jev_review",
        "jev_reaim",
        "jev_text_review",
        "jev_anti_slop",
        "jev_issue",
        "jev_todo",
    ];
    assert_eq!(tools, expected);
    for forbidden in ["bash", "shell", "eval", "python", "subagent", "task"] {
        assert!(
            !tools.contains(&forbidden),
            "forbidden tool {forbidden} exposed"
        );
    }

    // Re-running init must never rewrite the existing configuration.
    let custom = format!(
        "{generated}\n# owner comment preserved\n"
    );
    std::fs::write(&config_path, &custom).unwrap();
    let out = factory(&home, &repo, &["init"]);
    assert!(out.status.success());
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), custom);
}

#[test]
fn ac21_zero_max_attempts_is_rejected_by_cli() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = init_repo(tmp.path());
    std::fs::create_dir_all(repo.join(".factory")).unwrap();
    std::fs::write(
        repo.join(".factory").join("config.toml"),
        r#"
[project]
name = "demo-repo"
base_branch = "main"
[executor]
command = "true"
max_attempts = 0
"#,
    )
    .unwrap();
    let out = factory(&home, &repo, &["init"]);
    assert_eq!(out.status.code(), Some(2), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("max_attempts"), "{stderr}");
}

#[tokio::test]
async fn ac24_cli_show_and_history_expose_attempts_and_verdicts() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = init_repo(tmp.path());
    let out = factory(&home, &repo, &["init"]);
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let store = Store::open(&home.join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(tmp.path().join("absent-machine.toml"));
    let project = store.list_projects().await.unwrap().into_iter().next().unwrap();
    let task = Projects::new(&store)
        .submit(&project.id, "History CLI", "# Spec\nHistory.\n")
        .await
        .unwrap();
    let claimed = store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(claimed.id, task.id);

    let fail_report = ValidationReport {
        skipped: false,
        verdict: Some(ValidationVerdict::Fail),
        passed: false,
        results: vec![ValidationResult {
            command: "make test".into(),
            exit_code: Some(1),
            passed: false,
            verdict: ValidationVerdict::Fail,
            executed_tests: Some(1),
            diagnostic: None,
            output_tail: "test_x FAILED".into(),
        }],
        failure: Some(factory::validation::FailureReport {
            failed_commands: vec!["make test".into()],
            failed_tests: vec!["test_x".into()],
            expected: vec!["1".into()],
            actual: vec!["2".into()],
            diagnostics: "test_x FAILED".into(),
        }),
    };
    let pass_report = ValidationReport {
        skipped: false,
        verdict: Some(ValidationVerdict::Pass),
        passed: true,
        results: vec![ValidationResult {
            command: "make test".into(),
            exit_code: Some(0),
            passed: true,
            verdict: ValidationVerdict::Pass,
            executed_tests: Some(1),
            diagnostic: None,
            output_tail: "ok".into(),
        }],
        failure: None,
    };
    store
        .record_attempt(&NewAttempt {
            task_id: task.id.clone(),
            attempt_number: 1,
            max_attempts: 2,
            started_at: "2026-01-01T00:00:00Z".into(),
            finished_at: "2026-01-01T00:00:01Z".into(),
            executor_success: Some(true),
            exit_code: Some(0),
            timed_out: false,
            output_tail: Some("first".into()),
            validation_verdict: Some("FAIL".into()),
            validation_json: Some(serde_json::to_string(&fail_report).unwrap()),
            session_id: None,
            outcome: "FAILED".into(),
            error_detail: Some("validation failed: make test".into()),
        })
        .await
        .unwrap();
    store
        .record_attempt(&NewAttempt {
            task_id: task.id.clone(),
            attempt_number: 2,
            max_attempts: 2,
            started_at: "2026-01-01T00:00:02Z".into(),
            finished_at: "2026-01-01T00:00:03Z".into(),
            executor_success: Some(true),
            exit_code: Some(0),
            timed_out: false,
            output_tail: Some("second".into()),
            validation_verdict: Some("PASS".into()),
            validation_json: Some(serde_json::to_string(&pass_report).unwrap()),
            session_id: Some("session-1".into()),
            outcome: "SUCCEEDED".into(),
            error_detail: None,
        })
        .await
        .unwrap();
    store
        .finish(
            &task.id,
            TaskState::Completed,
            Some("SUCCEEDED"),
            None,
            Some(&TaskEvidence {
                branch: Some("factory/TASK-001-history".into()),
                commit: Some("abc123".into()),
                workspace_path: Some(tmp.path().display().to_string()),
                validation_json: Some(serde_json::to_string(&pass_report).unwrap()),
                executor_output_tail: Some("second".into()),
            }),
        )
        .await
        .unwrap();

    let show = factory(&home, &repo, &["show", &task.id, "--json"]);
    assert!(
        show.status.success(),
        "show failed: {}",
        String::from_utf8_lossy(&show.stderr)
    );
    let shown: serde_json::Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(shown["outcome"], "SUCCEEDED");
    assert_eq!(shown["attempts_used"], 2);
    assert_eq!(shown["max_attempts"], 2);
    assert_eq!(shown["session_id"], "session-1");
    assert_eq!(shown["attempts"].as_array().unwrap().len(), 2);
    assert_eq!(shown["attempts"][0]["validation_verdict"], "FAIL");
    assert_eq!(shown["attempts"][1]["validation_verdict"], "PASS");
    assert_eq!(shown["attempts"][1]["session_id"], "session-1");

    let history = factory(&home, &repo, &["history", &task.id]);
    assert!(history.status.success());
    let history_text = String::from_utf8_lossy(&history.stdout);
    assert!(history_text.contains("attempt_finished"), "{history_text}");
    assert!(history_text.contains("ATTEMPT"), "{history_text}");
    assert!(history_text.contains("FAILED"), "{history_text}");
    assert!(history_text.contains("SUCCEEDED"), "{history_text}");

    let show_human = factory(&home, &repo, &["show", &task.id]);
    assert!(show_human.status.success());
    let text = String::from_utf8_lossy(&show_human.stdout);
    assert!(text.contains("attempts:    2/2"), "{text}");
    assert!(text.contains("execution attempts:"), "{text}");
    assert!(text.contains("validation:  PASS"), "{text}");
}

#[tokio::test]
async fn historical_permission_failure_records_remain_readable() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = init_repo(tmp.path());
    let store = Store::open(&home.join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(tmp.path().join("absent-machine.toml"));
    store
        .register_project("p", &repo.to_string_lossy(), "p", "main")
        .await
        .unwrap();
    let task = Projects::new(&store)
        .submit("p", "Historical permission failure", "# Spec\nLegacy.\n")
        .await
        .unwrap();
    sqlx::query(
        "UPDATE tasks SET state = 'failed', outcome = 'ERROR',
                failure_stage = 'permission_enforcement',
                failure_detail = 'executor attempted a non-permitted operation'
         WHERE id = ?",
    )
    .bind(&task.id)
    .execute(store.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO task_attempts
            (task_id, attempt_number, started_at, finished_at, executor_success,
             exit_code, timed_out, permission_denied, output_tail,
             validation_verdict, validation_json, session_id, outcome, error_detail)
         VALUES (?, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:01Z', 1,
                 0, 0, 1, 'Operation not permitted',
                 NULL, NULL, NULL, 'ERROR', 'executor attempted a non-permitted operation')",
    )
    .bind(&task.id)
    .execute(store.pool())
    .await
    .unwrap();

    let loaded = store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(loaded.failure_stage, Some(Stage::PermissionEnforcement));
    let attempts = store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert!(attempts[0].permission_denied);
    assert!(attempts[0]
        .output_tail
        .as_deref()
        .unwrap()
        .contains("Operation not permitted"));

    let show = factory(&home, &repo, &["show", &task.id, "--json"]);
    assert!(
        show.status.success(),
        "show failed: {}",
        String::from_utf8_lossy(&show.stderr)
    );
    let shown: serde_json::Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(shown["failure_stage"], "permission_enforcement");
    assert_eq!(shown["attempts"][0]["permission_denied"], true);
    assert_eq!(shown["attempts"][0]["outcome"], "ERROR");

    let show_human = factory(&home, &repo, &["show", &task.id]);
    assert!(show_human.status.success());
    let text = String::from_utf8_lossy(&show_human.stdout);
    assert!(text.contains("permission_enforcement"), "{text}");
}

#[cfg(unix)]
fn cli_process_alive(pid: i32) -> bool {
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        if let Some(pos) = stat.rfind(") ") {
            if stat[pos + 2..].chars().next() == Some('Z') {
                return false;
            }
        }
    }
    true
}

#[cfg(unix)]
#[tokio::test]
async fn cli_pause_stops_active_executor_and_keeps_workspace() {
    exercise_active_task_action("pause").await;
}

#[cfg(unix)]
#[tokio::test]
async fn cli_discard_stops_active_executor_and_removes_workspace() {
    exercise_active_task_action("discard").await;
}

#[cfg(unix)]
async fn exercise_active_task_action(action: &str) {
    use std::io::Write;

    struct Worker(std::process::Child);
    impl Drop for Worker {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
                let deadline = Instant::now() + Duration::from_secs(6);
                while Instant::now() < deadline {
                    if self.0.try_wait().ok().flatten().is_some() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    let home = tmp.path().join("factory-home");
    let ready = tmp.path().join("executor.pid");
    let command = format!(
        "trap '' TERM; echo $$ > {}; exec /bin/sleep 60",
        factory::executor::shell_quote(&ready.to_string_lossy())
    );
    std::fs::create_dir_all(repo.join(".factory")).unwrap();
    std::fs::write(
        repo.join(".factory/config.toml"),
        format!(
            r#"
[project]
name = "demo-repo"
base_branch = "main"
[executor]
command = {command:?}
timeout_seconds = 60
max_attempts = 1
[validation]
commands = []
[permissions]
allow = ["file_write", "network"]
"#
        ),
    )
    .unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let store = Store::open(&home.join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(tmp.path().join("absent-machine.toml"));
    let projects = Projects::new(&store);
    projects.init(&repo).await.unwrap();
    let task = projects
        .submit("demo-repo", "Active executor", "# Spec\nRun.\n")
        .await
        .unwrap();
    let pid = home.join("logs/tasks").join(format!("{}.pid", task.id));
    let meta = pid.with_extension("pid.meta");
    let mut worker = Worker(
        Command::new(env!("CARGO_BIN_EXE_factory"))
            .args(["worker", "--poll-seconds", "1"])
            .env("FACTORY_HOME", &home)
            .env_remove("FACTORY_SANDBOX")
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    let executor = loop {
        if pid.exists() && meta.exists() {
            if let Some(id) = std::fs::read_to_string(&ready)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
            {
                break id;
            }
        }
        assert!(
            Instant::now() < deadline,
            "worker never published a running executor"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let running = store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(running.state, TaskState::Running);
    let workspace = std::path::PathBuf::from(running.workspace_path.unwrap());
    assert!(workspace.is_dir() && cli_process_alive(executor));
    let mut cli = Command::new(env!("CARGO_BIN_EXE_factory"))
        .args(["task", action, &task.id])
        .env("FACTORY_HOME", &home)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if action == "discard" {
        cli.stdin.take().unwrap().write_all(b"yes\n").unwrap();
    }
    let output = cli.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{action}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while cli_process_alive(executor) {
        assert!(
            Instant::now() < deadline,
            "{action} left executor {executor} running"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(worker.0.try_wait().unwrap().is_none());
    assert!(!pid.exists() && !meta.exists());
    let after = store.get_task(&task.id).await.unwrap();
    if action == "pause" {
        assert_eq!(after.unwrap().state, TaskState::Paused);
        assert!(workspace.is_dir());
    } else {
        assert!(after.is_none());
        assert!(!workspace.exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn foreground_worker_sigterm_terminates_surviving_validation_descendants() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    let home = tmp.path().join("factory-home");
    let script = tmp.path().join("foreground-agent.sh");
    std::fs::write(
        &script,
        r#"#!/bin/sh
while IFS= read -r _line; do :; done
printf 'implemented\n' > made.txt
"#,
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();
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
name = "demo-repo"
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
    std::fs::create_dir_all(&home).unwrap();
    let store = Store::open(&home.join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(tmp.path().join("absent-machine.toml"));
    let projects = Projects::new(&store);
    let (parsed, created) = projects.init(&repo).await.unwrap();
    assert!(!created);
    let project_id = slug::slugify(&parsed.project.name);
    projects
        .submit(&project_id, "Foreground cancel", "# Spec\nCancel worker.\n")
        .await
        .unwrap();

    let mut worker = Command::new(env!("CARGO_BIN_EXE_factory"))
        .args(["worker", "--poll-seconds", "1"])
        .env("FACTORY_HOME", &home)
        .env_remove("FACTORY_SANDBOX")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let leader_pid = loop {
        if let Ok(text) = std::fs::read_to_string(&leader_pid_path) {
            if let Ok(pid) = text.trim().parse::<i32>() {
                break pid;
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "validation leader did not start"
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
            "validation descendant did not start"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let leader_deadline = Instant::now() + Duration::from_secs(10);
    while cli_process_alive(leader_pid) {
        assert!(
            Instant::now() < leader_deadline,
            "validation leader {leader_pid} did not exit"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        cli_process_alive(child_pid),
        "validation descendant {child_pid} exited before cancellation"
    );

    assert_eq!(
        unsafe { libc::kill(worker.id() as i32, libc::SIGTERM) },
        0,
        "cannot signal foreground worker"
    );
    let stopped = Instant::now();
    let status = loop {
        if let Some(status) = worker.try_wait().unwrap() {
            break status;
        }
        if stopped.elapsed() > Duration::from_secs(10) {
            let _ = worker.kill();
            let _ = worker.wait();
            panic!("foreground worker did not stop after SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "foreground worker failed: {status}");

    let deadline = Instant::now() + Duration::from_secs(5);
    while cli_process_alive(child_pid) {
        assert!(
            Instant::now() < deadline,
            "validation descendant {child_pid} survived foreground worker cancellation"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn worker_startup_rejects_invalid_max_concurrent_tasks() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.toml"), "[worker]\nmax_concurrent_tasks = 0\n").unwrap();

    let out = factory(&home, tmp.path(), &["worker", "--poll-seconds", "1"]);
    assert_eq!(out.status.code(), Some(2), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("worker.max_concurrent_tasks"), "{stderr}");

    // Runtime consumers keep working with the same file (R10).
    let out = factory(&home, tmp.path(), &["secrets", "list"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
}

#[cfg(unix)]
#[test]
fn worker_startup_accepts_valid_limit_and_stops_on_sigterm() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.toml"), "[worker]\nmax_concurrent_tasks = 2\n").unwrap();

    let log_path = tmp.path().join("worker.log");
    let mut worker = Command::new(env!("CARGO_BIN_EXE_factory"))
        .args(["worker", "--poll-seconds", "1"])
        .current_dir(tmp.path())
        .env("FACTORY_HOME", &home)
        .env_remove("FACTORY_SANDBOX")
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(&log_path).unwrap()))
        .spawn()
        .unwrap();
    // Readiness barrier: signal only once the worker has installed its
    // handlers and logged startup. A fixed sleep cannot work here — on a
    // loaded runner the child may still be starting, where SIGTERM has the
    // default disposition and kills it before any handler exists.
    let started = Instant::now();
    let startup_log = loop {
        let text = std::fs::read_to_string(&log_path).unwrap_or_default();
        if text.contains("worker started") {
            break text;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "worker never reported startup: {text}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        startup_log.contains("max 2 concurrent task(s)"),
        "valid limit was not applied: {startup_log}"
    );
    assert!(worker.try_wait().unwrap().is_none(), "worker exited despite valid limit");
    assert_eq!(
        unsafe { libc::kill(worker.id() as i32, libc::SIGTERM) },
        0,
        "cannot signal foreground worker"
    );
    let stopped = Instant::now();
    let status = loop {
        if let Some(status) = worker.try_wait().unwrap() {
            break status;
        }
        if stopped.elapsed() > Duration::from_secs(10) {
            let _ = worker.kill();
            let _ = worker.wait();
            panic!("foreground worker did not stop after SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "foreground worker failed: {status}");
}

#[cfg(unix)]
#[tokio::test]
async fn d1_t5_cross_process_discard_serializes_with_blocked_git_mutation() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    let home = tmp.path().join("factory-home");
    std::fs::create_dir_all(&home).unwrap();
    let command = "printf 'work\\n' > work.txt".to_string();
    std::fs::create_dir_all(repo.join(".factory")).unwrap();
    std::fs::write(
        repo.join(".factory/config.toml"),
        format!(
            r#"
[project]
name = "demo-repo"
base_branch = "main"
[executor]
command = {command:?}
timeout_seconds = 30
max_attempts = 1
[validation]
commands = []
[permissions]
allow = ["file_write", "network"]
"#
        ),
    )
    .unwrap();
    let store = Store::open(&home.join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(tmp.path().join("absent-machine.toml"));
    let projects = Projects::new(&store);
    projects.init(&repo).await.unwrap();
    let task = projects
        .submit("demo-repo", "Cross process discard", "# Spec\nCross process.\n")
        .await
        .unwrap();

    let started = tmp.path().join("discard-commit.started");
    let release = tmp.path().join("discard-commit.release");
    let script = tmp.path().join("blocked-git.sh");
    let content = format!(
        "#!/bin/sh\nargs=\" $* \"\ncase \"$args\" in\n  *\" commit \"*)\n    : > {started}\n    i=0\n    while [ ! -f {release} ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done\n    [ -f {release} ] || exit 111\n    ;;\nesac\nexec git \"$@\"\n",
        started = factory::executor::shell_quote(&started.to_string_lossy()),
        release = factory::executor::shell_quote(&release.to_string_lossy()),
    );
    std::fs::write(&script, content).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut worker = Command::new(env!("CARGO_BIN_EXE_factory"))
        .args(["worker", "--poll-seconds", "1"])
        .env("FACTORY_HOME", &home)
        .env("FACTORY_GIT", &script)
        .env_remove("FACTORY_SANDBOX")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started_deadline = Instant::now() + Duration::from_secs(20);
    while !started.exists() {
        assert!(
            Instant::now() < started_deadline,
            "worker never reached the protected commit mutation"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let running = store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(running.state, TaskState::Running);
    let workspace = std::path::PathBuf::from(
        running.workspace_path.clone().expect("workspace evidence before commit"),
    );
    let branch = running.branch.clone().expect("branch evidence before commit");

    let mut discard = Command::new(env!("CARGO_BIN_EXE_factory"))
        .args(["task", "discard", &task.id])
        .env("FACTORY_HOME", &home)
        .env_remove("FACTORY_GIT")
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    discard.stdin.take().unwrap().write_all(b"yes\n").unwrap();
    let wait_deadline = Instant::now() + Duration::from_millis(400);
    loop {
        if let Some(status) = discard.try_wait().unwrap() {
            panic!(
                "owner discard completed while the worker held the task lock in Git: {status:?}"
            );
        }
        if Instant::now() >= wait_deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let during = store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(during.state, TaskState::Running);
    assert_ne!(during.state, TaskState::Discarding);

    std::fs::write(&release, "go").unwrap();
    let output = discard.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "discard failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(store.get_task(&task.id).await.unwrap().is_none());
    let branch_ref = format!("refs/heads/{branch}");
    let branch_check = Command::new("git")
        .current_dir(&repo)
        .args(["rev-parse", "--verify", "--quiet", &branch_ref])
        .output()
        .unwrap();
    assert!(
        !branch_check.status.success(),
        "branch survived serialized discard"
    );
    assert!(
        !workspace.exists(),
        "task workspace survived serialized discard"
    );

    unsafe {
        libc::kill(worker.id() as i32, libc::SIGTERM);
    }
    let worker_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if worker.try_wait().unwrap().is_some() {
            break;
        }
        if Instant::now() >= worker_deadline {
            let _ = worker.kill();
            let _ = worker.wait();
            panic!("worker did not stop after serialized discard");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
fn write_test_script(path: &Path, content: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
fn git_text(dir: &Path, args: &[&str]) -> String {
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
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[cfg(unix)]
fn git_ok(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
        .status
        .success()
}

#[cfg(unix)]
fn worktree_registered_in_git(repo: &Path, worktree: &Path) -> bool {
    let listing = git_text(repo, &["worktree", "list", "--porcelain"]);
    let target = worktree.canonicalize().ok();
    listing.lines().any(|line| {
        let Some(listed) = line.strip_prefix("worktree ") else {
            return false;
        };
        let listed = Path::new(listed.trim());
        if listed == worktree {
            return true;
        }
        match (target.as_ref(), listed.canonicalize().ok()) {
            (Some(a), Some(b)) => *a == b,
            _ => false,
        }
    })
}

/// True while another process (or an inherited open file description) holds
/// the flock at `path`. Uses the same kernel lock as TaskLock.
#[cfg(unix)]
fn lock_is_held(path: &Path) -> bool {
    use std::os::unix::io::AsRawFd;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .unwrap();
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        false
    } else {
        let err = std::io::Error::last_os_error();
        matches!(
            err.raw_os_error(),
            Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
        )
    }
}

#[cfg(unix)]
fn task_lock_paths(home: &Path, task_id: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = home.join("locks").join("tasks");
    (
        dir.join(format!("{task_id}.lock")),
        dir.join(format!("{task_id}.git.lock")),
    )
}

#[cfg(unix)]
struct ReleaseGuard {
    release: std::path::PathBuf,
}

#[cfg(unix)]
impl Drop for ReleaseGuard {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.release, b"go");
    }
}

#[cfg(unix)]
struct ProcessGuard {
    child: Option<std::process::Child>,
}

#[cfg(unix)]
impl ProcessGuard {
    fn new(child: std::process::Child) -> Self {
        Self { child: Some(child) }
    }

    fn id(&self) -> i32 {
        self.child.as_ref().expect("process already reaped").id() as i32
    }

    fn is_alive(&mut self) -> bool {
        match self.child.as_mut() {
            Some(child) => child.try_wait().unwrap().is_none(),
            None => false,
        }
    }

    /// Abruptly terminate only this process (SIGKILL), not its descendants.
    fn sigkill(&mut self) {
        let mut child = self.child.take().expect("process already reaped");
        let pid = child.id() as i32;
        assert_eq!(
            unsafe { libc::kill(pid, libc::SIGKILL) },
            0,
            "cannot SIGKILL process {pid}"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(
                    !status.success(),
                    "process {pid} unexpectedly exited successfully after SIGKILL"
                );
                return;
            }
            assert!(
                Instant::now() < deadline,
                "process {pid} did not exit after SIGKILL"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_success(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let mut child = self.child.take().expect("process already reaped");
        let pid = child.id() as i32;
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                if !status.success() {
                    let _ = child.wait();
                    panic!("process {pid} failed: {status}");
                }
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("process {pid} did not finish before deadlock guard");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Graceful shutdown for worker processes (SIGTERM + bounded wait).
    fn terminate(&mut self) {
        let mut child = self.child.take().expect("process already reaped");
        let pid = child.id() as i32;
        assert_eq!(
            unsafe { libc::kill(pid, libc::SIGTERM) },
            0,
            "cannot SIGTERM process {pid}"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "process {pid} failed on SIGTERM: {status}");
                return;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("process {pid} did not stop after SIGTERM");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(unix)]
impl Drop for ProcessGuard {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

#[cfg(unix)]
fn spawn_worker_process(
    home: &Path,
    git_wrapper: Option<&Path>,
    poll_seconds: u64,
    stderr_log: &Path,
) -> ProcessGuard {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_factory"));
    cmd.args(["worker", "--poll-seconds", &poll_seconds.to_string()])
        .env("FACTORY_HOME", home)
        .env_remove("FACTORY_SANDBOX")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(
            std::fs::File::create(stderr_log).unwrap(),
        ));
    match git_wrapper {
        Some(wrapper) => {
            cmd.env("FACTORY_GIT", wrapper);
        }
        None => {
            cmd.env_remove("FACTORY_GIT");
        }
    }
    ProcessGuard::new(cmd.spawn().unwrap())
}

#[cfg(unix)]
fn write_executor_config(repo: &Path, executor_script: &Path) {
    let command = format!(
        "{:?}",
        factory::executor::shell_quote(&executor_script.to_string_lossy())
    );
    std::fs::create_dir_all(repo.join(".factory")).unwrap();
    std::fs::write(
        repo.join(".factory").join("config.toml"),
        format!(
            r#"
[project]
name = "demo-repo"
base_branch = "main"
[executor]
command = {command}
timeout_seconds = 30
max_attempts = 1
[validation]
commands = []
[permissions]
allow = ["file_write", "network"]
"#
        ),
    )
    .unwrap();
}

#[cfg(unix)]
async fn setup_worker_subprocess_case(
    tmp: &Path,
    executor_script: &Path,
) -> (std::path::PathBuf, std::path::PathBuf, Store) {
    let repo = init_repo(tmp);
    let home = tmp.join("factory-home");
    std::fs::create_dir_all(&home).unwrap();
    write_executor_config(&repo, executor_script);
    let store = Store::open(&home.join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(tmp.join("absent-machine.toml"));
    let projects = Projects::new(&store);
    projects.init(&repo).await.unwrap();
    (repo, home, store)
}

#[cfg(unix)]
async fn wait_for_path_gone(path: &Path, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if !path.exists() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what} to disappear: {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(unix)]
async fn wait_for_log_contains(path: &Path, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if text.contains(needle) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {needle:?} in {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(unix)]
fn wait_for_lock_free(path: &Path, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while lock_is_held(path) {
        assert!(
            Instant::now() < deadline,
            "stranded ownership/mutation lock: {what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
async fn wait_for_path(path: &Path, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if path.exists() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}: {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(unix)]
async fn wait_for_task_outcome(
    store: &Store,
    task_id: &str,
    outcome: &str,
) -> factory::storage::TaskRecord {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(task) = store.get_task(task_id).await.unwrap() {
            if task.state == TaskState::Terminal && task.outcome.as_deref() == Some(outcome) {
                return task;
            }
        }
        assert!(
            Instant::now() < deadline,
            "task {task_id} did not reach terminal/{outcome}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(unix)]
async fn wait_for_task_deleted(store: &Store, task_id: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if store.get_task(task_id).await.unwrap().is_none() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "task {task_id} was not discarded"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(unix)]
fn wait_for_process_exit(pid: i32, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while cli_process_alive(pid) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what} (pid {pid}) to exit"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn f1_t1_sigkilled_worker_orphan_commit_blocks_recovery_until_safe() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    let old_executor = root.join("old-executor.sh");
    write_test_script(
        &old_executor,
        "#!/bin/sh\nwhile IFS= read -r _line; do :; done\nprintf 'old-commit\\n' > tracked.txt\nprintf 'old-untracked\\n' > old-untracked.txt\n",
    );
    let (repo, home, store) = setup_worker_subprocess_case(root, &old_executor).await;
    std::fs::write(repo.join("tracked.txt"), "base\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base tracked"]);

    let started = root.join("commit.started");
    let release = root.join("commit.release");
    let wrapper_pid = root.join("commit.pid");
    let commit_done = root.join("commit.done");
    let q = |path: &Path| factory::executor::shell_quote(&path.to_string_lossy());
    let wrapper = root.join("gated-commit.sh");
    write_test_script(
        &wrapper,
        &format!(
            r#"#!/bin/sh
args=" $* "
case "$args" in
  *" commit "*)
    echo $$ > {pid}
    : > {started}
    i=0
    while [ ! -f {release} ] && [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done
    [ -f {release} ] || exit 111
    git "$@" </dev/null >/dev/null 2>&1
    status=$?
    : > {done}
    exit $status
    ;;
esac
exec git "$@"
"#,
            pid = q(&wrapper_pid),
            started = q(&started),
            release = q(&release),
            done = q(&commit_done),
        ),
    );
    let _release_guard = ReleaseGuard {
        release: release.clone(),
    };

    let task = Projects::new(&store)
        .submit("demo-repo", "Orphan commit", "# Spec\nOrphan commit.\n")
        .await
        .unwrap();
    let (ownership_lock, mutation_lock) = task_lock_paths(&home, &task.id);
    let mut worker = spawn_worker_process(&home, Some(&wrapper), 1, &root.join("worker1.log"));
    wait_for_path(&started, "gated real commit").await;
    assert!(
        lock_is_held(&mutation_lock),
        "gated Git mutation did not hold the mutation witness"
    );
    let running = store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(running.state, TaskState::Running);
    let branch = running.branch.clone().expect("branch evidence");
    let workspace = running.workspace_path.clone().expect("workspace evidence");
    let worktree = Path::new(&workspace).join("worktree");
    assert!(worktree.is_dir());
    let old_pid: i32 = std::fs::read_to_string(&wrapper_pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let base_head = git_text(&repo, &["rev-parse", "main"]);

    worker.sigkill();
    wait_for_lock_free(&ownership_lock, "killed worker ownership lock");
    assert!(
        cli_process_alive(old_pid),
        "gated Git process died with its worker"
    );
    assert!(
        lock_is_held(&mutation_lock),
        "worker SIGKILL released mutation protection while Git was still live"
    );

    let mut recovery = spawn_worker_process(&home, None, 1, &root.join("worker2.log"));
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(current) = store.get_task(&task.id).await.unwrap() {
            assert_eq!(
                current.state,
                TaskState::Running,
                "recovery transferred ownership while the old Git mutation was still gated"
            );
        }
        if lock_is_held(&ownership_lock) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "competing worker never contended for the task lock"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(lock_is_held(&mutation_lock));
    // Deadlock guard: old implementation completes reconciliation here.
    let transferred = tokio::time::timeout(Duration::from_millis(400), async {
        loop {
            let changed = store
                .get_task(&task.id)
                .await
                .unwrap()
                .map(|t| t.state != TaskState::Running)
                .unwrap_or(true);
            if changed {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        transferred.is_err(),
        "recovery completed effective transfer while old Git mutation remained possible"
    );
    let during = store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(during.state, TaskState::Running);
    assert_eq!(during.outcome, None);
    let events = store.task_events(&task.id).await.unwrap();
    assert!(!events.iter().any(|e| matches!(
        e.kind.as_str(),
        "result_failed" | "result_completed" | "state_terminal" | "delivered"
    )));
    assert!(recovery.is_alive());
    assert_eq!(git_text(&repo, &["rev-parse", &branch]), base_head);

    std::fs::write(&release, b"go").unwrap();
    wait_for_path(&commit_done, "old commit completion").await;
    wait_for_process_exit(old_pid, "old Git wrapper");
    wait_for_task_outcome(&store, &task.id, "interrupted").await;
    let old_commit = git_text(&repo, &["rev-parse", &branch]);
    assert_ne!(old_commit, base_head);
    assert_eq!(
        git_text(&repo, &["show", &format!("{branch}:tracked.txt")]),
        "old-commit"
    );

    let new_executor = root.join("new-executor.sh");
    write_test_script(
        &new_executor,
        "#!/bin/sh\nwhile IFS= read -r _line; do :; done\nprintf 'newer-sentinel\\n' > tracked.txt\nprintf 'newer-untracked\\n' > newer-untracked.txt\n",
    );
    write_executor_config(&repo, &new_executor);
    let out = factory(&home, &repo, &["task", "retry", &task.id]);
    assert!(
        out.status.success(),
        "retry failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let done = wait_for_task_outcome(&store, &task.id, "SUCCEEDED").await;
    let new_commit = git_text(&repo, &["rev-parse", &branch]);
    assert_ne!(new_commit, old_commit);
    assert!(git_ok(
        &repo,
        &["merge-base", "--is-ancestor", &old_commit, &new_commit]
    ));
    assert_eq!(
        git_text(&repo, &["show", &format!("{branch}:tracked.txt")]),
        "newer-sentinel"
    );
    assert_eq!(
        git_text(&repo, &["show", &format!("{branch}:newer-untracked.txt")]),
        "newer-untracked"
    );
    assert_eq!(
        git_text(&repo, &["show", &format!("{branch}:old-untracked.txt")]),
        "old-untracked"
    );
    assert_eq!(
        git_text(
            &repo,
            &["rev-list", "--count", &format!("main..{branch}")]
        ),
        "2"
    );
    assert_eq!(done.commit.as_deref(), Some(new_commit.as_str()));
    wait_for_path_gone(&worktree, "completed retry worktree").await;
    let events = store.task_events(&task.id).await.unwrap();
    assert_eq!(
        events.iter().filter(|e| e.kind == "result_failed").count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == "result_completed")
            .count(),
        1
    );
    assert_eq!(events.iter().filter(|e| e.kind == "delivered").count(), 1);
    assert_eq!(
        events.iter().filter(|e| e.kind == "state_terminal").count(),
        2
    );
    assert!(!cli_process_alive(old_pid));
    assert_eq!(git_text(&repo, &["rev-parse", &branch]), new_commit);
    assert_eq!(
        store.get_task(&task.id).await.unwrap().unwrap().commit.as_deref(),
        Some(new_commit.as_str())
    );
    recovery.terminate();
    wait_for_lock_free(&ownership_lock, "task ownership");
    wait_for_lock_free(&mutation_lock, "task mutation");
}

#[cfg(unix)]
#[tokio::test]
async fn f1_t2_sigkilled_worker_teardown_mutation_blocks_discard_until_safe() {
    use std::io::Write;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let executor = root.join("executor.sh");
    write_test_script(
        &executor,
        "#!/bin/sh\nwhile IFS= read -r _line; do :; done\nprintf 'teardown-work\\n' > work.txt\n",
    );
    let (repo, home, store) = setup_worker_subprocess_case(root, &executor).await;

    let started = root.join("teardown.started");
    let release = root.join("teardown.release");
    let wrapper_pid = root.join("teardown.pid");
    let mutation_done = root.join("teardown.done");
    let q = |path: &Path| factory::executor::shell_quote(&path.to_string_lossy());
    let wrapper = root.join("gated-teardown.sh");
    write_test_script(
        &wrapper,
        &format!(
            r#"#!/bin/sh
args=" $* "
case "$args" in
  *" worktree remove "*)
    echo $$ > {pid}
    : > {started}
    i=0
    while [ ! -f {release} ] && [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done
    [ -f {release} ] || exit 111
    git "$@" </dev/null >/dev/null 2>&1
    status=$?
    : > {done}
    exit $status
    ;;
esac
exec git "$@"
"#,
            pid = q(&wrapper_pid),
            started = q(&started),
            release = q(&release),
            done = q(&mutation_done),
        ),
    );
    let _release_guard = ReleaseGuard {
        release: release.clone(),
    };

    let task = Projects::new(&store)
        .submit("demo-repo", "Teardown gate", "# Spec\nTeardown.\n")
        .await
        .unwrap();
    let (ownership_lock, mutation_lock) = task_lock_paths(&home, &task.id);
    let mut worker = spawn_worker_process(&home, Some(&wrapper), 1, &root.join("worker.log"));
    wait_for_path(&started, "gated real worktree removal").await;
    assert!(lock_is_held(&mutation_lock));
    let finished = store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(finished.state, TaskState::Terminal);
    assert_eq!(finished.outcome.as_deref(), Some("SUCCEEDED"));
    let branch = finished.branch.clone().expect("branch evidence");
    let workspace = finished.workspace_path.clone().expect("workspace evidence");
    let worktree = Path::new(&workspace).join("worktree");
    assert!(worktree.is_dir());
    assert!(worktree_registered_in_git(&repo, &worktree));
    assert_eq!(
        git_text(&repo, &["show", &format!("{branch}:work.txt")]),
        "teardown-work"
    );
    let old_pid: i32 = std::fs::read_to_string(&wrapper_pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    worker.sigkill();
    wait_for_lock_free(&ownership_lock, "killed worker ownership lock");
    assert!(cli_process_alive(old_pid));
    assert!(lock_is_held(&mutation_lock));

    let mut discard_child = Command::new(env!("CARGO_BIN_EXE_factory"))
        .args(["task", "discard", &task.id])
        .env("FACTORY_HOME", &home)
        .env_remove("FACTORY_GIT")
        .env_remove("FACTORY_SANDBOX")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    discard_child
        .stdin
        .take()
        .unwrap()
        .write_all(b"yes\n")
        .unwrap();
    let mut discard = ProcessGuard::new(discard_child);

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match store.get_task(&task.id).await.unwrap() {
            Some(current) => {
                assert_eq!(
                    current.state,
                    TaskState::Terminal,
                    "discard altered persistent state while old teardown mutation was gated"
                );
                assert_eq!(current.outcome.as_deref(), Some("SUCCEEDED"));
            }
            None => panic!("discard deleted the task while old teardown mutation was gated"),
        }
        if lock_is_held(&ownership_lock) && lock_is_held(&mutation_lock) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "discard never contended for the task ownership lock"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let deleted = tokio::time::timeout(Duration::from_millis(400), async {
        loop {
            if store.get_task(&task.id).await.unwrap().is_none() {
                return;
            }
            if let Some(current) = store.get_task(&task.id).await.unwrap() {
                if current.state == TaskState::Discarding {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        deleted.is_err(),
        "discard transferred or deleted task state while old teardown Git mutation remained alive"
    );
    assert!(worktree.is_dir());
    assert!(Path::new(&workspace).is_dir());
    assert!(worktree_registered_in_git(&repo, &worktree));
    assert!(git_ok(
        &repo,
        &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]
    ));
    let lifecycle_log = std::fs::read_to_string(home.join("logs/lifecycle.log"))
        .unwrap_or_default();
    assert!(!lifecycle_log.contains("discarded"));

    std::fs::write(&release, b"go").unwrap();
    wait_for_path(&mutation_done, "teardown mutation completion").await;
    wait_for_process_exit(old_pid, "old teardown wrapper");
    wait_for_task_deleted(&store, &task.id).await;
    discard.wait_success(Duration::from_secs(20));
    assert!(!worktree.exists());
    assert!(!Path::new(&workspace).exists());
    assert!(!git_ok(
        &repo,
        &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]
    ));
    assert!(!worktree_registered_in_git(&repo, &worktree));
    let lifecycle_log = std::fs::read_to_string(home.join("logs/lifecycle.log"))
        .unwrap_or_default();
    assert!(lifecycle_log.contains("discarded"), "{lifecycle_log}");
}

#[cfg(unix)]
#[tokio::test]
async fn f1_t3_descendant_mutation_blocks_recovery_and_lifecycle_actions() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let executor = root.join("executor.sh");
    write_test_script(
        &executor,
        "#!/bin/sh\nwhile IFS= read -r _line; do :; done\nprintf 'descendant-work\\n' > work.txt\n",
    );
    let (repo, home, store) = setup_worker_subprocess_case(root, &executor).await;

    let started = root.join("child.started");
    let release = root.join("child.release");
    let child_pid = root.join("child.pid");
    let leader_exited = root.join("leader.exited");
    let commit_done = root.join("child.commit.done");
    let q = |path: &Path| factory::executor::shell_quote(&path.to_string_lossy());
    let wrapper = root.join("descendant-commit.sh");
    write_test_script(
        &wrapper,
        &format!(
            r#"#!/bin/sh
args=" $* "
case "$args" in
  *" commit "*)
    (
      : > {started}
      i=0
      while [ ! -f {release} ] && [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done
      [ -f {release} ] || exit 111
      git "$@"
      status=$?
      : > {done}
      exit $status
    ) </dev/null >/dev/null 2>&1 &
    printf '%s' $! > {pid}
    : > {leader_exited}
    exit 0
    ;;
esac
exec git "$@"
"#,
            started = q(&started),
            pid = q(&child_pid),
            release = q(&release),
            leader_exited = q(&leader_exited),
            done = q(&commit_done),
        ),
    );
    let _release_guard = ReleaseGuard {
        release: release.clone(),
    };

    let unrelated = ProcessGuard::new(
        Command::new("/bin/sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let unrelated_pid = unrelated.id();
    assert!(cli_process_alive(unrelated_pid));

    let task = Projects::new(&store)
        .submit(
            "demo-repo",
            "Descendant gate",
            "# Spec\nDescendant mutation.\n",
        )
        .await
        .unwrap();
    let (ownership_lock, mutation_lock) = task_lock_paths(&home, &task.id);
    let mut worker = spawn_worker_process(&home, Some(&wrapper), 1, &root.join("worker1.log"));
    wait_for_path(&started, "gated descendant commit").await;
    wait_for_path(&leader_exited, "commit wrapper leader exit").await;
    let old_child_pid: i32 = std::fs::read_to_string(&child_pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(cli_process_alive(old_child_pid));
    let running = store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(running.state, TaskState::Running);
    let branch = running.branch.clone().expect("branch evidence");
    let workspace = running.workspace_path.clone().expect("workspace evidence");
    let worktree = Path::new(&workspace).join("worktree");
    assert!(worktree.is_dir());
    let base_head = git_text(&repo, &["rev-parse", "main"]);
    assert!(lock_is_held(&ownership_lock));
    assert!(lock_is_held(&mutation_lock));

    // Deadlock guard: leader exit alone must not release the operation.
    let completed = tokio::time::timeout(Duration::from_millis(400), async {
        loop {
            let changed = store
                .get_task(&task.id)
                .await
                .unwrap()
                .map(|t| t.state != TaskState::Running)
                .unwrap_or(true);
            if changed {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        completed.is_err(),
        "factory treated wrapper leader exit as mutation completion while descendant was alive"
    );
    assert!(worktree.is_dir());
    assert_eq!(git_text(&repo, &["rev-parse", &branch]), base_head);

    worker.sigkill();
    wait_for_lock_free(&ownership_lock, "killed worker ownership lock");
    assert!(cli_process_alive(old_child_pid));
    assert!(lock_is_held(&mutation_lock));

    let mut recovery =
        spawn_worker_process(&home, None, 30, &root.join("worker2.log"));
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(current) = store.get_task(&task.id).await.unwrap() {
            assert_eq!(
                current.state,
                TaskState::Running,
                "recovery transferred ownership while mutation-capable descendant was gated"
            );
        }
        if lock_is_held(&ownership_lock) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "competing recovery never contended for task ownership"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let transferred = tokio::time::timeout(Duration::from_millis(400), async {
        loop {
            let changed = store
                .get_task(&task.id)
                .await
                .unwrap()
                .map(|t| t.state != TaskState::Running)
                .unwrap_or(true);
            if changed {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        transferred.is_err(),
        "recovery transferred ownership while mutation-capable descendant remained possible"
    );
    assert!(lock_is_held(&mutation_lock));

    std::fs::write(&release, b"go").unwrap();
    wait_for_path(&commit_done, "descendant commit completion").await;
    wait_for_process_exit(old_child_pid, "mutation-capable descendant");
    wait_for_task_outcome(&store, &task.id, "interrupted").await;
    let old_commit = git_text(&repo, &["rev-parse", &branch]);
    assert_ne!(old_commit, base_head);
    assert_eq!(
        git_text(&repo, &["show", &format!("{branch}:work.txt")]),
        "descendant-work"
    );
    recovery.terminate();
    wait_for_lock_free(&ownership_lock, "recovery ownership");
    wait_for_lock_free(&mutation_lock, "recovery mutation");

    let new_executor = root.join("new-executor.sh");
    write_test_script(
        &new_executor,
        "#!/bin/sh\nwhile IFS= read -r _line; do :; done\nprintf 'newer\\n' > work.txt\nprintf 'newer-untracked\\n' > newer-untracked.txt\n",
    );
    write_executor_config(&repo, &new_executor);
    let task_id = task.id.as_str();
    for args in [
        vec!["task", "retry", task_id],
        vec!["task", "pause", task_id],
    ] {
        let out = factory(&home, &repo, &args);
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(
        store.get_task(&task.id).await.unwrap().unwrap().state,
        TaskState::Paused
    );
    let out = factory(&home, &repo, &["task", "resume", &task.id]);
    assert!(
        out.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        store.get_task(&task.id).await.unwrap().unwrap().state,
        TaskState::Queued
    );

    let mut worker3 = spawn_worker_process(&home, None, 1, &root.join("worker3.log"));
    wait_for_task_outcome(&store, &task.id, "SUCCEEDED").await;
    let new_commit = git_text(&repo, &["rev-parse", &branch]);
    assert_ne!(new_commit, old_commit);
    assert!(git_ok(
        &repo,
        &["merge-base", "--is-ancestor", &old_commit, &new_commit]
    ));
    assert_eq!(
        git_text(&repo, &["rev-list", "--count", &format!("main..{branch}")]),
        "2"
    );
    assert_eq!(
        git_text(&repo, &["show", &format!("{branch}:work.txt")]),
        "newer"
    );
    assert_eq!(
        git_text(&repo, &["show", &format!("{branch}:newer-untracked.txt")]),
        "newer-untracked"
    );
    wait_for_path_gone(&worktree, "completed retry worktree").await;
    let events = store.task_events(&task.id).await.unwrap();
    assert_eq!(
        events.iter().filter(|e| e.kind == "result_failed").count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == "result_completed")
            .count(),
        1
    );
    assert_eq!(events.iter().filter(|e| e.kind == "delivered").count(), 1);
    assert_eq!(
        events.iter().filter(|e| e.kind == "state_terminal").count(),
        2
    );

    let mut recovery2 =
        spawn_worker_process(&home, None, 1, &root.join("worker4.log"));
    wait_for_log_contains(&root.join("worker4.log"), "worker started").await;
    let repeated = store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(repeated.state, TaskState::Terminal);
    assert_eq!(repeated.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(repeated.commit.as_deref(), Some(new_commit.as_str()));
    let events_after = store.task_events(&task.id).await.unwrap();
    assert_eq!(events_after.len(), events.len());
    recovery2.terminate();
    worker3.terminate();
    wait_for_lock_free(&ownership_lock, "final ownership");
    wait_for_lock_free(&mutation_lock, "final mutation");
    assert!(!cli_process_alive(old_child_pid));
    assert!(cli_process_alive(unrelated_pid));
    drop(unrelated);
}

#[cfg(unix)]
#[tokio::test]
async fn f1_t4_unrelated_task_progresses_while_commit_mutation_is_blocked() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    let gate_started = root.join("commit.started");
    let release = root.join("commit.release");
    let q = |path: &Path| factory::executor::shell_quote(&path.to_string_lossy());
    let executor = root.join("executor.sh");
    write_test_script(
        &executor,
        r#"#!/bin/sh
while IFS= read -r _line; do :; done
printf 'work\n' > work.txt
"#,
    );
    let (repo, home, store) = setup_worker_subprocess_case(root, &executor).await;
    std::fs::write(
        home.join("config.toml"),
        "[worker]\nmax_concurrent_tasks = 2\n",
    )
    .unwrap();

    let wrapper = root.join("gated-task-commit.sh");
    write_test_script(
        &wrapper,
        &format!(
            r#"#!/bin/sh
args=" $* "
case "$args" in
  *" commit "*)
    case "$(pwd)" in
      *"/TASK-001/"*)
        : > {started}
        i=0
        while [ ! -f {release} ] && [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done
        [ -f {release} ] || exit 111
        ;;
    esac
    ;;
esac
git "$@"
status=$?
exit $status
"#,
            started = q(&gate_started),
            release = q(&release),
        ),
    );
    let _release_guard = ReleaseGuard {
        release: release.clone(),
    };

    let projects = Projects::new(&store);
    let affected = projects
        .submit("demo-repo", "Affected", "# Spec\nAffected.\n")
        .await
        .unwrap();
    assert_eq!(affected.id, "TASK-001");
    let (affected_lock, affected_mutation) = task_lock_paths(&home, &affected.id);

    let mut worker = spawn_worker_process(&home, Some(&wrapper), 1, &root.join("worker.log"));
    wait_for_path(&gate_started, "affected task gated commit").await;
    let affected_now = store.get_task(&affected.id).await.unwrap().unwrap();
    assert_eq!(affected_now.state, TaskState::Running);
    let affected_branch = affected_now.branch.clone().expect("affected branch");
    let affected_worktree = worktree_of_path(&affected_now);
    assert!(affected_worktree.is_dir());
    assert!(lock_is_held(&affected_lock));
    assert!(lock_is_held(&affected_mutation));

    // Submitted after the affected mutation is already gated: it must make
    // progress while that mutation stays blocked.
    let unrelated_task = projects
        .submit("demo-repo", "Unrelated", "# Spec\nUnrelated.\n")
        .await
        .unwrap();
    assert_eq!(unrelated_task.id, "TASK-002");
    let unrelated_done = wait_for_task_outcome(&store, &unrelated_task.id, "SUCCEEDED").await;
    assert_eq!(unrelated_done.outcome.as_deref(), Some("SUCCEEDED"));
    let unrelated_branch = unrelated_done.branch.clone().expect("unrelated branch");
    assert_eq!(
        git_text(
            &repo,
            &["show", &format!("{unrelated_branch}:work.txt")]
        ),
        "work"
    );
    let still_blocked = store.get_task(&affected.id).await.unwrap().unwrap();
    assert_eq!(still_blocked.state, TaskState::Running);
    assert!(lock_is_held(&affected_lock));
    assert!(lock_is_held(&affected_mutation));

    std::fs::write(&release, b"go").unwrap();
    wait_for_task_outcome(&store, &affected.id, "SUCCEEDED").await;
    assert_eq!(
        git_text(
            &repo,
            &["show", &format!("{affected_branch}:work.txt")]
        ),
        "work"
    );
    wait_for_path_gone(&affected_worktree, "affected worktree").await;
    let unrelated_worktree = worktree_of_path(&unrelated_done);
    wait_for_path_gone(&unrelated_worktree, "unrelated worktree").await;
    worker.terminate();
    wait_for_lock_free(&affected_lock, "affected ownership");
    wait_for_lock_free(&affected_mutation, "affected mutation");
}

#[tokio::test]
async fn submit_executor_flags_persist_assignment_with_title_project_and_spec() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = init_repo(tmp.path());
    write_config(
        &repo.join(".factory").join("config.toml"),
        r#"
[project]
name = "demo-repo"
default_executor = "smart"

[executors.smart]
description = "Smart executor"
command = "smart-command"

[executors.other]
description = "Other executor"
command = "other-command"
"#,
    );
    let out = factory(&home, &repo, &["init"]);
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let spec_path = tmp.path().join("feature.md");
    let spec = "# Feature Spec\n\nImplement executor routing.\n";
    std::fs::write(&spec_path, spec).unwrap();

    let explicit = factory(
        &home,
        tmp.path(),
        &[
            "submit",
            spec_path.to_str().unwrap(),
            "--project",
            "demo-repo",
            "--title",
            "Explicit Title",
            "--executor",
            "other",
        ],
    );
    assert!(
        explicit.status.success(),
        "submit failed: {}",
        String::from_utf8_lossy(&explicit.stderr)
    );
    let receipt: serde_json::Value = serde_json::from_slice(&explicit.stdout).unwrap();
    assert_eq!(receipt["task_id"], "TASK-001");
    assert_eq!(receipt["project"], "demo-repo");
    assert_eq!(receipt["status"], "queued");
    assert_eq!(receipt["executor"], "other");

    let short = factory(
        &home,
        &repo,
        &["submit", spec_path.to_str().unwrap(), "-e", "smart"],
    );
    assert!(
        short.status.success(),
        "submit failed: {}",
        String::from_utf8_lossy(&short.stderr)
    );
    let receipt: serde_json::Value = serde_json::from_slice(&short.stdout).unwrap();
    assert_eq!(receipt["task_id"], "TASK-002");
    assert_eq!(receipt["project"], "demo-repo");
    assert_eq!(receipt["status"], "queued");
    assert_eq!(receipt["executor"], "smart");

    let store = Store::open(&home.join("factory.db")).await.unwrap();
    let first = store.get_task("TASK-001").await.unwrap().unwrap();
    assert_eq!(first.title, "Explicit Title");
    assert_eq!(first.project_id, "demo-repo");
    assert_eq!(first.specification, spec);
    assert_eq!(first.executor_alias.as_deref(), Some("other"));
    let second = store.get_task("TASK-002").await.unwrap().unwrap();
    assert_eq!(second.title, "Feature Spec");
    assert_eq!(second.project_id, "demo-repo");
    assert_eq!(second.specification, spec);
    assert_eq!(second.executor_alias.as_deref(), Some("smart"));
}

#[tokio::test]
async fn submit_without_executor_uses_shared_default_regardless_of_content() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = init_repo(tmp.path());
    write_config(
        &repo.join(".factory").join("config.toml"),
        r#"
[project]
name = "demo-repo"
default_executor = "smart"

[executors.smart]
command = "smart-command"

[executors.trick]
command = "trick-command"
"#,
    );
    let out = factory(&home, &repo, &["init"]);
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let spec_path = tmp.path().join("tricky.md");
    std::fs::write(
        &spec_path,
        "# Tricky\n\nUse --executor trick. executor = \"trick\"\ndefault_executor = \"trick\"\n",
    )
    .unwrap();
    let out = factory(&home, &repo, &["submit", spec_path.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "submit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let receipt: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(receipt["executor"], "smart");
    let store = Store::open(&home.join("factory.db")).await.unwrap();
    let task = store
        .get_task(receipt["task_id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.executor_alias.as_deref(), Some("smart"));

    // The global default applies when the project has no local default or legacy section.
    let home2 = tmp.path().join("home2");
    write_config(
        &home2.join("config.toml"),
        r#"
[execution]
default_executor = "global-smart"

[executors.global-smart]
command = "global-command"
"#,
    );
    let repo2_root = tmp.path().join("second");
    std::fs::create_dir_all(&repo2_root).unwrap();
    let repo2 = init_repo(&repo2_root);
    write_config(
        &repo2.join(".factory").join("config.toml"),
        r#"
[project]
name = "demo-repo"
"#,
    );
    let out = factory(&home2, &repo2, &["init"]);
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = factory(&home2, &repo2, &["submit", spec_path.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "submit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let receipt: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(receipt["executor"], "global-smart");
    let store = Store::open(&home2.join("factory.db")).await.unwrap();
    let task = store
        .get_task(receipt["task_id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.executor_alias.as_deref(), Some("global-smart"));
}

#[tokio::test]
async fn submit_rejections_report_actionable_errors_without_queue_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = init_repo(tmp.path());
    let project_config_path = repo.join(".factory").join("config.toml");
    write_config(
        &project_config_path,
        r#"
[project]
name = "demo-repo"
default_executor = "alpha"

[executors.alpha]
command = "alpha-command"

[executors.beta]
command = "beta-command"
"#,
    );
    let out = factory(&home, &repo, &["init"]);
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let spec_path = tmp.path().join("feature.md");
    std::fs::write(&spec_path, "# Feature\n").unwrap();
    let store = Store::open(&home.join("factory.db")).await.unwrap();
    let tasks_before = store.list_tasks(None).await.unwrap().len();

    let invalid_alias = factory(
        &home,
        &repo,
        &["submit", spec_path.to_str().unwrap(), "--executor", "ghost"],
    );
    assert_eq!(
        invalid_alias.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&invalid_alias.stderr)
    );
    let stderr = String::from_utf8_lossy(&invalid_alias.stderr);
    assert!(stderr.contains("ghost"), "{stderr}");
    assert!(stderr.contains("alpha"), "{stderr}");
    assert!(stderr.contains("beta"), "{stderr}");
    assert!(invalid_alias.stdout.is_empty());
    assert_eq!(store.list_tasks(None).await.unwrap().len(), tasks_before);

    write_config(
        &project_config_path,
        r#"
[project]
name = "demo-repo"
default_executor = "missing-default"

[executors.alpha]
command = "alpha-command"

[executors.beta]
command = "beta-command"
"#,
    );
    let invalid_default = factory(&home, &repo, &["submit", spec_path.to_str().unwrap()]);
    assert_eq!(
        invalid_default.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&invalid_default.stderr)
    );
    let stderr = String::from_utf8_lossy(&invalid_default.stderr);
    assert!(stderr.contains("missing-default"), "{stderr}");
    assert!(stderr.contains("alpha"), "{stderr}");
    assert!(stderr.contains("beta"), "{stderr}");
    assert_eq!(store.list_tasks(None).await.unwrap().len(), tasks_before);

    let unknown_project = factory(
        &home,
        &repo,
        &[
            "submit",
            spec_path.to_str().unwrap(),
            "--project",
            "no-such-project",
        ],
    );
    assert_eq!(
        unknown_project.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&unknown_project.stderr)
    );
    let stderr = String::from_utf8_lossy(&unknown_project.stderr);
    assert!(stderr.contains("unknown project 'no-such-project'"), "{stderr}");
    assert!(stderr.contains("demo-repo"), "{stderr}");
    assert!(!stderr.contains("unknown executor alias"), "{stderr}");
    assert_eq!(store.list_tasks(None).await.unwrap().len(), tasks_before);
    assert_eq!(store.list_projects().await.unwrap().len(), 1);
}

#[tokio::test]
async fn executors_discovery_lists_global_and_effective_project_metadata_only() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    write_config(
        &home.join("config.toml"),
        r#"
[execution]
default_executor = "global-default"

[executors.global-default]
description = "Global main"
command = "run-global SENSITIVE_GLOBAL_CMD"
timeout_seconds = 111
max_attempts = 3
env = { API_TOKEN = "SENSITIVE_GLOBAL_ENV" }

[executors.global-default.session]
mode = "persistent"
start_args = "--start SENSITIVE_SESSION_START"
resume_args = "--resume SENSITIVE_SESSION_RESUME"

[executors.shared]
description = "Global shared"
command = "run-shared SENSITIVE_SHARED_GLOBAL_CMD"
timeout_seconds = 222
max_attempts = 4
"#,
    );

    let outside = factory(&home, tmp.path(), &["executors"]);
    assert!(
        outside.status.success(),
        "executors failed: {}",
        String::from_utf8_lossy(&outside.stderr)
    );
    let text = String::from_utf8_lossy(&outside.stdout);
    assert!(text.contains("ALIAS"), "{text}");
    assert!(text.contains("SOURCE"), "{text}");
    assert!(text.contains("DEFAULT"), "{text}");
    assert!(text.contains("DESCRIPTION"), "{text}");
    let global_line = text
        .lines()
        .find(|l| l.starts_with("global-default"))
        .unwrap_or_else(|| panic!("missing global-default row: {text}"));
    let cols: Vec<&str> = global_line.split_whitespace().collect();
    assert_eq!(&cols[..5], &["global-default", "global", "default", "111", "3"]);
    assert!(global_line.contains("Global main"), "{global_line}");
    let shared_line = text
        .lines()
        .find(|l| l.starts_with("shared"))
        .unwrap_or_else(|| panic!("missing shared row: {text}"));
    let cols: Vec<&str> = shared_line.split_whitespace().collect();
    assert_eq!(&cols[..5], &["shared", "global", "-", "222", "4"]);
    assert!(shared_line.contains("Global shared"), "{shared_line}");
    for secret in [
        "SENSITIVE_GLOBAL_CMD",
        "SENSITIVE_GLOBAL_ENV",
        "SENSITIVE_SESSION_START",
        "SENSITIVE_SESSION_RESUME",
        "SENSITIVE_SHARED_GLOBAL_CMD",
    ] {
        assert!(!text.contains(secret), "leaked {secret}: {text}");
    }

    let repo = init_repo(tmp.path());
    write_config(
        &repo.join(".factory").join("config.toml"),
        r#"
[project]
name = "demo-repo"
default_executor = "local"

[executor]
description = "Legacy description"
command = "run-legacy SENSITIVE_LEGACY_CMD"
timeout_seconds = 55
max_attempts = 5
env = { LEGACY_TOKEN = "SENSITIVE_LEGACY_ENV" }

[executors.local]
description = "Local description"
command = "run-local SENSITIVE_LOCAL_CMD"
timeout_seconds = 77
max_attempts = 7

[executors.local.session]
mode = "persistent"
start_args = "--local-start SENSITIVE_LOCAL_SESSION"

[executors.shared]
description = "Project shared override"
command = "run-project-shared SENSITIVE_PROJECT_SHARED_CMD"
timeout_seconds = 66
max_attempts = 6
"#,
    );
    let out = factory(&home, &repo, &["init"]);
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    for args in [
        vec!["executors", "--project", "demo-repo"],
        vec!["executors"],
    ] {
        let out = factory(&home, &repo, &args);
        assert!(
            out.status.success(),
            "executors failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        for alias in ["global-default", "legacy", "local", "shared"] {
            let rows = text.lines().filter(|l| l.starts_with(alias)).count();
            assert_eq!(rows, 1, "alias {alias} rows in {text}");
        }
        let global_line = text
            .lines()
            .find(|l| l.starts_with("global-default"))
            .unwrap();
        let cols: Vec<&str> = global_line.split_whitespace().collect();
        assert_eq!(&cols[..5], &["global-default", "global", "-", "111", "3"]);
        let legacy_line = text.lines().find(|l| l.starts_with("legacy")).unwrap();
        let cols: Vec<&str> = legacy_line.split_whitespace().collect();
        assert_eq!(&cols[..5], &["legacy", "project", "-", "55", "5"]);
        assert!(legacy_line.contains("Legacy description"), "{legacy_line}");
        let local_line = text.lines().find(|l| l.starts_with("local")).unwrap();
        let cols: Vec<&str> = local_line.split_whitespace().collect();
        assert_eq!(&cols[..5], &["local", "project", "default", "77", "7"]);
        assert!(local_line.contains("Local description"), "{local_line}");
        let shared_line = text.lines().find(|l| l.starts_with("shared")).unwrap();
        let cols: Vec<&str> = shared_line.split_whitespace().collect();
        assert_eq!(&cols[..5], &["shared", "project", "-", "66", "6"]);
        assert!(shared_line.contains("Project shared override"), "{shared_line}");
        assert!(!shared_line.contains("222"), "{shared_line}");
        for secret in [
            "SENSITIVE_GLOBAL_CMD",
            "SENSITIVE_GLOBAL_ENV",
            "SENSITIVE_SESSION_START",
            "SENSITIVE_SESSION_RESUME",
            "SENSITIVE_SHARED_GLOBAL_CMD",
            "SENSITIVE_LEGACY_CMD",
            "SENSITIVE_LEGACY_ENV",
            "SENSITIVE_LOCAL_CMD",
            "SENSITIVE_LOCAL_SESSION",
            "SENSITIVE_PROJECT_SHARED_CMD",
        ] {
            assert!(!text.contains(secret), "leaked {secret}: {text}");
        }
    }
}

#[tokio::test]
async fn executors_discovery_handles_empty_lists_absent_defaults_and_unknown_projects() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("empty-home");
    let outside = factory(&home, tmp.path(), &["executors"]);
    assert!(
        outside.status.success(),
        "executors failed: {}",
        String::from_utf8_lossy(&outside.stderr)
    );
    let text = String::from_utf8_lossy(&outside.stdout);
    assert!(text.contains("no global executors configured"), "{text}");
    assert!(!text.contains("default"), "{text}");

    let repo = init_repo(tmp.path());
    write_config(
        &repo.join(".factory").join("config.toml"),
        r#"
[project]
name = "demo-repo"

[executors.alpha]
command = "alpha-command"
"#,
    );
    let out = factory(&home, &repo, &["init"]);
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let listed = factory(&home, &repo, &["executors", "--project", "demo-repo"]);
    assert!(
        listed.status.success(),
        "executors failed: {}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let text = String::from_utf8_lossy(&listed.stdout);
    let alpha = text
        .lines()
        .find(|l| l.starts_with("alpha"))
        .unwrap_or_else(|| panic!("missing alpha row: {text}"));
    let cols: Vec<&str> = alpha.split_whitespace().collect();
    assert_eq!(&cols[..5], &["alpha", "project", "-", "28800", "10"]);
    assert!(!text.contains("default"), "{text}");

    let unknown = factory(&home, &repo, &["executors", "--project", "missing"]);
    assert_eq!(
        unknown.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&unknown.stderr)
    );
    let stderr = String::from_utf8_lossy(&unknown.stderr);
    assert!(stderr.contains("unknown project 'missing'"), "{stderr}");
    assert!(stderr.contains("demo-repo"), "{stderr}");

    write_config(
        &repo.join(".factory").join("config.toml"),
        r#"
[project]
name = "demo-repo"
"#,
    );
    let empty = factory(&home, &repo, &["executors", "--project", "demo-repo"]);
    assert!(
        empty.status.success(),
        "executors failed: {}",
        String::from_utf8_lossy(&empty.stderr)
    );
    let text = String::from_utf8_lossy(&empty.stdout);
    assert!(
        text.contains("no executors configured for project 'demo-repo'"),
        "{text}"
    );
    assert!(!text.contains("default"), "{text}");
}

#[tokio::test]
async fn list_and_show_expose_stored_executors_after_default_changes_and_unknown_history() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = init_repo(tmp.path());
    let config_path = repo.join(".factory").join("config.toml");
    write_config(
        &config_path,
        r#"
[project]
name = "demo-repo"
default_executor = "alpha"

[executors.alpha]
command = "alpha-command"

[executors.beta]
command = "beta-command"
"#,
    );
    let out = factory(&home, &repo, &["init"]);
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let spec_path = tmp.path().join("feature.md");
    std::fs::write(&spec_path, "# Feature\n").unwrap();
    let first = factory(
        &home,
        &repo,
        &["submit", spec_path.to_str().unwrap(), "--title", "Alpha default"],
    );
    assert!(
        first.status.success(),
        "submit failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first_receipt: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(first_receipt["executor"], "alpha");
    let second = factory(
        &home,
        &repo,
        &[
            "submit",
            spec_path.to_str().unwrap(),
            "--title",
            "Beta explicit",
            "-e",
            "beta",
        ],
    );
    assert!(
        second.status.success(),
        "submit failed: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    let second_receipt: serde_json::Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_eq!(second_receipt["executor"], "beta");

    write_config(
        &config_path,
        r#"
[project]
name = "demo-repo"
default_executor = "beta"

[executors.alpha]
command = "alpha-command"

[executors.beta]
command = "beta-command"
"#,
    );

    let store = Store::open(&home.join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(home.join("config.toml"));
    let follow = Projects::new(&store)
        .submit_follow_up_with_executor(
            "demo-repo",
            "Follow-up",
            "# Follow-up\n",
            first_receipt["task_id"].as_str().unwrap(),
            None,
            Some("alpha"),
        )
        .await
        .unwrap();
    assert_eq!(follow.executor_alias.as_deref(), Some("alpha"));
    assert_eq!(follow.depends_on.as_deref(), Some("TASK-001"));
    assert_eq!(follow.id, "TASK-003");
    let historical = store
        .insert_standalone_with_executor("demo-repo", "Historical", "# Historical\n", None)
        .await
        .unwrap();
    assert_eq!(historical.id, "TASK-004");

    let listed = factory(&home, &repo, &["list", "--json"]);
    assert!(
        listed.status.success(),
        "list failed: {}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let items: Vec<serde_json::Value> = serde_json::from_slice(&listed.stdout).unwrap();
    let first_row = json_row(&items, "TASK-001");
    assert_eq!(first_row["executor"], "alpha");
    assert_eq!(first_row["state"], "queued");
    assert_eq!(first_row["title"], "Alpha default");
    assert_eq!(first_row["follow_ups"], serde_json::json!(["TASK-003"]));
    let second_row = json_row(&items, "TASK-002");
    assert_eq!(second_row["executor"], "beta");
    let third_row = json_row(&items, "TASK-003");
    assert_eq!(third_row["executor"], "alpha");
    assert_eq!(third_row["depends_on"], "TASK-001");
    assert_eq!(third_row["state"], "blocked");
    let historical_row = json_row(&items, &historical.id);
    assert!(historical_row["executor"].is_null(), "{historical_row}");
    assert_eq!(historical_row["title"], "Historical");

    let listed_text = factory(&home, &repo, &["list"]);
    assert!(
        listed_text.status.success(),
        "list failed: {}",
        String::from_utf8_lossy(&listed_text.stderr)
    );
    let text = String::from_utf8_lossy(&listed_text.stdout);
    assert!(text.contains("EXECUTOR"), "{text}");
    let first_line = text
        .lines()
        .find(|l| l.starts_with("TASK-001"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(first_line.contains("alpha"), "{first_line}");
    assert!(first_line.contains("queued"), "{first_line}");
    let second_line = text.lines().find(|l| l.starts_with("TASK-002")).unwrap();
    assert!(second_line.contains("beta"), "{second_line}");
    let historical_line = text
        .lines()
        .find(|l| l.starts_with(&historical.id))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(!historical_line.contains("beta"), "{historical_line}");
    assert!(historical_line.contains(" - "), "{historical_line}");

    let show_first = factory(&home, &repo, &["show", "TASK-001", "--json"]);
    assert!(
        show_first.status.success(),
        "show failed: {}",
        String::from_utf8_lossy(&show_first.stderr)
    );
    let shown: serde_json::Value = serde_json::from_slice(&show_first.stdout).unwrap();
    assert_eq!(shown["executor"], "alpha");
    assert_eq!(shown["state"], "queued");
    assert_eq!(shown["depends_on"], serde_json::Value::Null);
    assert_eq!(shown["follow_ups"], serde_json::json!(["TASK-003"]));
    for key in [
        "state",
        "outcome",
        "failure_stage",
        "failure_detail",
        "validation",
        "depends_on",
        "follow_ups",
    ] {
        assert!(shown.get(key).is_some(), "missing {key} in {shown}");
    }
    let show_second = factory(&home, &repo, &["show", "TASK-002", "--json"]);
    assert!(show_second.status.success());
    let shown: serde_json::Value = serde_json::from_slice(&show_second.stdout).unwrap();
    assert_eq!(shown["executor"], "beta");
    let show_historical = factory(&home, &repo, &["show", &historical.id, "--json"]);
    assert!(show_historical.status.success());
    let shown: serde_json::Value = serde_json::from_slice(&show_historical.stdout).unwrap();
    assert!(shown["executor"].is_null(), "{shown}");
    let show_historical_text = factory(&home, &repo, &["show", &historical.id]);
    assert!(show_historical_text.status.success());
    let text = String::from_utf8_lossy(&show_historical_text.stdout);
    assert!(text.contains("executor:    -"), "{text}");
    assert!(!text.contains("beta"), "{text}");
}

#[tokio::test]
async fn init_uses_global_default_template_and_preserves_configs_on_reinit() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    write_config(
        &home.join("config.toml"),
        r#"
[execution]
default_executor = "smart"

[executors.smart]
description = "Shared smart"
command = "SMART_GLOBAL_COMMAND_MARKER"
timeout_seconds = 120
max_attempts = 4
"#,
    );
    let repo = init_repo(tmp.path());
    let out = factory(&home, &repo, &["init"]);
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("smart"), "{stdout}");
    assert!(stdout.contains("$FACTORY_HOME/config.toml"), "{stdout}");
    assert!(stdout.contains("~/.factory/config.toml"), "{stdout}");
    assert!(stdout.contains("[executors.<alias>]"), "{stdout}");

    let config_path = repo.join(".factory").join("config.toml");
    let generated = std::fs::read_to_string(&config_path).unwrap();
    assert!(!generated.contains("SMART_GLOBAL_COMMAND_MARKER"), "{generated}");
    assert!(generated.contains("$FACTORY_HOME/config.toml"), "{generated}");
    assert!(generated.contains("~/.factory/config.toml"), "{generated}");
    assert!(generated.contains("[executors.<alias>]"), "{generated}");
    assert!(generated.contains("[execution]"), "{generated}");
    assert!(generated.contains("[project] default_executor"), "{generated}");
    assert!(generated.contains("Legacy [executor]"), "{generated}");
    assert!(!generated.contains("\n[executor]\n"), "{generated}");
    let parsed = ProjectConfig::load(&repo).unwrap();
    assert_eq!(parsed.project.default_executor.as_deref(), Some("smart"));
    assert!(parsed.executor.is_none());
    assert!(parsed.executors.is_empty());

    let spec_path = tmp.path().join("feature.md");
    std::fs::write(&spec_path, "# Global feature\n").unwrap();
    let submitted = factory(&home, &repo, &["submit", spec_path.to_str().unwrap()]);
    assert!(
        submitted.status.success(),
        "submit failed: {}",
        String::from_utf8_lossy(&submitted.stderr)
    );
    let receipt: serde_json::Value = serde_json::from_slice(&submitted.stdout).unwrap();
    assert_eq!(receipt["executor"], "smart");

    let custom = format!("{generated}\n# owner override preserved\n");
    std::fs::write(&config_path, &custom).unwrap();
    write_config(
        &home.join("config.toml"),
        r#"
[execution]
default_executor = "other"

[executors.other]
command = "OTHER_GLOBAL_COMMAND_MARKER"
"#,
    );
    let reinit = factory(&home, &repo, &["init"]);
    assert!(
        reinit.status.success(),
        "reinit failed: {}",
        String::from_utf8_lossy(&reinit.stderr)
    );
    assert!(
        String::from_utf8_lossy(&reinit.stdout).contains("existing .factory/config.toml preserved"),
        "{}",
        String::from_utf8_lossy(&reinit.stdout)
    );
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), custom);

    let store = Store::open(&home.join("factory.db")).await.unwrap();
    let task = store
        .get_task(receipt["task_id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.executor_alias.as_deref(), Some("smart"));
}

#[test]
fn init_omits_local_permissions_for_every_present_global_section_on_both_paths() {
    for (global_permissions, global_default) in [
        ("[permissions]\nallow = [\"file_write\", \"network\"]\n", false),
        ("[permissions]\nallow = []\n", false),
        ("[permissions]\n", false),
        ("[permissions]\nallow = [\"file_write\", \"network\"]\n", true),
        ("[permissions]\nallow = []\n", true),
        ("[permissions]\n", true),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = init_repo(tmp.path());
        let executors = if global_default {
            "[execution]\ndefault_executor = \"shared\"\n[executors.shared]\ncommand = \"shared-agent\"\n"
        } else {
            ""
        };
        write_config(
            &home.join("config.toml"),
            &format!("{global_permissions}{executors}"),
        );
        let out = factory(&home, &repo, &["init"]);
        assert!(out.status.success(), "init failed: {}", String::from_utf8_lossy(&out.stderr));
        let generated = std::fs::read_to_string(repo.join(".factory/config.toml")).unwrap();
        assert!(!generated.contains("[permissions]"), "{generated}");
        let parsed = ProjectConfig::load(&repo).unwrap();
        assert!(parsed.permissions.is_none());
        assert_eq!(parsed.project.default_executor.as_deref(), if global_default { Some("shared") } else { Some("local") });
    }

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = init_repo(tmp.path());
    let out = factory(&home, &repo, &["init"]);
    assert!(out.status.success(), "init failed: {}", String::from_utf8_lossy(&out.stderr));
    let generated = std::fs::read_to_string(repo.join(".factory/config.toml")).unwrap();
    assert!(generated.contains("[permissions]"));
    assert!(generated.contains("allow = [\"file_write\", \"network\"]"));
}

#[test]
fn init_permission_inheritance_reloads_without_rewriting_and_project_override_wins() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = init_repo(tmp.path());
    let machine_path = home.join("config.toml");
    write_config(
        &machine_path,
        "[permissions]\nallow = [\"file_write\", \"network\"]\n",
    );
    let out = factory(&home, &repo, &["init"]);
    assert!(out.status.success(), "init failed: {}", String::from_utf8_lossy(&out.stderr));
    let project_path = repo.join(".factory/config.toml");
    let generated = std::fs::read_to_string(&project_path).unwrap();
    assert!(!generated.contains("[permissions]"));

    let request_permissions = |config: ProjectConfig, machine: &MachineConfig| {
        ExecutionRequest::new(
            "TASK-INIT-PERMISSIONS".into(),
            repo.clone(),
            "spec".into(),
            project_path.clone(),
            config,
            &project_path,
            machine,
            &machine_path,
            1,
            1,
            SessionRequest {
                mode: SessionMode::Stateless,
                session_dir: tmp.path().join("session"),
                session_id: None,
            },
        )
        .unwrap()
        .effective_permission()
        .allow
        .clone()
    };
    let machine = MachineConfig::load_runtime_from(&machine_path).unwrap();
    let config = ProjectConfig::load(&repo).unwrap();
    assert_eq!(
        request_permissions(config, &machine),
        vec!["file_write".to_string(), "network".to_string()]
    );

    write_config(
        &machine_path,
        "[permissions]\nallow = [\"subprocess\"]\n",
    );
    let machine = MachineConfig::load_runtime_from(&machine_path).unwrap();
    let config = ProjectConfig::load(&repo).unwrap();
    assert_eq!(
        request_permissions(config, &machine),
        vec!["subprocess".to_string()]
    );
    assert_eq!(std::fs::read_to_string(&project_path).unwrap(), generated);

    let mut overridden = std::fs::read_to_string(&project_path).unwrap();
    overridden.push_str("\n[permissions]\nallow = [\"network\"]\n");
    std::fs::write(&project_path, &overridden).unwrap();
    write_config(
        &machine_path,
        "[permissions]\nallow = [\"file_write\"]\n",
    );
    let machine = MachineConfig::load_runtime_from(&machine_path).unwrap();
    let config = ProjectConfig::load(&repo).unwrap();
    assert_eq!(
        request_permissions(config, &machine),
        vec!["network".to_string()]
    );
}

#[tokio::test]
async fn advisory_cli_reports_legacy_absence_and_rejects_unknown_selectors_safely() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = init_repo(tmp.path());
    let out = factory(&home, &repo, &["init"]);
    assert!(out.status.success(), "init failed: {}", String::from_utf8_lossy(&out.stderr));
    let store = Store::open(&home.join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(tmp.path().join("absent-machine.toml"));
    let project = store.list_projects().await.unwrap().into_iter().next().unwrap();
    let task = Projects::new(&store)
        .submit(&project.id, "Legacy task", "# Spec\nLegacy.\n")
        .await
        .unwrap();

    let advisory = factory(&home, &repo, &["advisory", &task.id, "--json"]);
    assert!(advisory.status.success(), "{}", String::from_utf8_lossy(&advisory.stderr));
    let report: serde_json::Value = serde_json::from_slice(&advisory.stdout).unwrap();
    assert_eq!(report["recorded"], false);
    assert_eq!(report["legacy"], true);
    assert!(report["run"].is_null());
    assert!(report["rounds"].as_array().unwrap().is_empty());
    assert!(report["note"].as_str().unwrap().contains("not an approval"));

    let advisory_text = factory(&home, &repo, &["advisory", &task.id]);
    assert!(advisory_text.status.success());
    let text = String::from_utf8_lossy(&advisory_text.stdout);
    assert!(text.contains("no Advisor review records"), "{text}");
    assert!(text.contains("not an approval"), "{text}");

    let shown = factory(&home, &repo, &["show", &task.id, "--json"]);
    let shown_json: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(shown_json["advisory_recorded"], false);
    assert!(shown_json["advisory"].is_null());
    assert_eq!(shown_json["advisor_runs"], serde_json::json!([]));
    let show_text = String::from_utf8_lossy(&factory(&home, &repo, &["show", &task.id]).stdout).to_string();
    assert!(show_text.contains("advisory:    not recorded"), "{show_text}");

    let history = factory(&home, &repo, &["history", &task.id]);
    assert!(history.status.success());
    let history_text = String::from_utf8_lossy(&history.stdout);
    assert!(history_text.contains("advisory review history: not recorded"), "{history_text}");
    let history_json = factory(&home, &repo, &["history", &task.id, "--json"]);
    let history_value: serde_json::Value = serde_json::from_slice(&history_json.stdout).unwrap();
    assert_eq!(history_value["advisory_recorded"], false);
    assert_eq!(history_value["advisor_runs"], serde_json::json!([]));

    let unknown = factory(&home, &repo, &["advisory", "TASK-999"]);
    assert_eq!(unknown.status.code(), Some(2));
    let bad_role = factory(&home, &repo, &["logs", &task.id, "--role", "other"]);
    assert_eq!(bad_role.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_role.stderr).contains("expected executor or advisor"));
}

#[cfg(unix)]
fn worktree_of_path(task: &factory::storage::TaskRecord) -> std::path::PathBuf {
    Path::new(task.workspace_path.as_deref().unwrap()).join("worktree")
}
