//! CLI integration coverage: generated default configuration, OMP/Jevstice
//! tool allowlist, configuration validation, and execution history exposure.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use factory::config::{ProjectConfig, SessionMode};
use factory::projects::Projects;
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
    assert_eq!(parsed.executor.timeout_seconds, 28_800);
    assert_eq!(parsed.executor.max_attempts, 10);
    assert_eq!(parsed.executor.session.mode, SessionMode::Persistent);
    assert!(parsed.executor.command.starts_with("omp --print"));
    assert!(parsed.executor.command.contains("--mode=json"));
    assert!(parsed.executor.command.contains("--model=local-llm/qfn3.8"));
    assert!(parsed.executor.command.contains("--no-extensions"));
    assert!(parsed.executor.command.contains("-e \"$HOME/.omp/jevstice\""));
    assert!(parsed.executor.command.contains("--no-lsp"));
    let command = &parsed.executor.command;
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
    assert_eq!(parsed.permissions.allow, vec!["file_write", "network"]);
    assert_eq!(
        parsed.logging.format,
        factory::config::LoggingFormat::OmpJson
    );
    assert!(parsed.logging.thoughts);
    assert!(parsed.logging.tools);
    assert!(parsed.logging.tool_results);
    assert!(parsed.logging.validation);
    assert_eq!(
        parsed.executor.session.resume_args(),
        r#"--resume="$FACTORY_SESSION_PATH""#
    );

    // Only file operations and native Jevstice tools are allowed.
    let tools_arg = parsed
        .executor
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
