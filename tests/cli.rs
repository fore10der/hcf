//! CLI integration coverage: generated default configuration, OMP/Jevstice
//! tool allowlist, configuration validation, and execution history exposure.

use std::path::Path;
use std::process::Command;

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
