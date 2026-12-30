//! End-to-end structured task logging coverage: OMP JSON adapation,
//! streaming validation, SQLite retention, CLI retrieval, redaction and
//! legacy migration.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use factory::config::ProjectConfig;
use factory::executor::{shell_quote, CommandExecutor};
use factory::git::Git;
use factory::lifecycle;
use factory::log_event::{LogEvent, LogKind, LogQuery, LogRole};
use factory::log_reporter::LogReporter;
use factory::orchestrator::Orchestrator;
use factory::projects::Projects;
use factory::secrets::{CredentialStore, SecretError};
use factory::storage::{NewTask, Store, TaskRecord};
use factory::task::TaskState;
use serde_json::json;

static FACTORY_HOME: LazyLock<PathBuf> = LazyLock::new(|| {
    let dir = std::env::temp_dir().join(format!("factory-logging-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("FACTORY_HOME", &dir);
    dir
});

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

fn touch_factory_home() {
    let _ = &*FACTORY_HOME;
}

fn git(dir: &Path, args: &[&str]) -> String {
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

struct Case {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
    store: Store,
    project_id: String,
}

fn build_config(
    command: &str,
    validation_commands: &[&str],
    max_attempts: u32,
    logging_block: &str,
) -> String {
    let cmds = validation_commands
        .iter()
        .map(|c| format!("{c:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    let logging = if logging_block.trim().is_empty() {
        String::new()
    } else {
        format!("\n[logging]\n{logging_block}\n")
    };
    format!(
        r#"
[project]
name = "{{NAME}}"
base_branch = "main"

[executor]
command = {command:?}
timeout_seconds = 30
max_attempts = {max_attempts}

[validation]
commands = [{cmds}]
timeout_seconds = 10

[permissions]
allow = ["file_write", "network", "subprocess"]
{logging}
"#
    )
}

async fn setup_case(config_template: &str) -> Case {
    touch_factory_home();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), "base\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base"]);
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let name = format!("log-{}-{}", std::process::id(), id);
    let config = config_template.replace("{NAME}", &name);
    std::fs::create_dir_all(repo.join(".factory")).unwrap();
    std::fs::write(repo.join(".factory/config.toml"), config).unwrap();

    let store = Store::open(&root.join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(root.join("absent-machine.toml"))
        .with_credentials(Arc::new(NoCreds));
    let (parsed, created) = Projects::new(&store).init(&repo).await.unwrap();
    assert!(!created);
    let project_id = slug::slugify(&parsed.project.name);
    Case {
        _tmp: tmp,
        root,
        repo,
        store,
        project_id,
    }
}

async fn submit(case: &Case, title: &str, spec: &str) -> TaskRecord {
    Projects::new(&case.store)
        .submit(&case.project_id, title, spec)
        .await
        .unwrap()
}

async fn run_claimed(case: &Case, claimed: TaskRecord, executor: CommandExecutor) -> TaskRecord {
    let id = claimed.id.clone();
    let orch = Orchestrator::new(
        case.store.clone(),
        Git::new(),
        Arc::new(executor),
    );
    orch.run_task(claimed).await.unwrap();
    case.store.get_task(&id).await.unwrap().unwrap()
}

fn command_executor(case: &Case) -> CommandExecutor {
    CommandExecutor::with_machine_config(
        Arc::new(NoCreds),
        case.root.join("absent-machine.toml"),
    )
    .with_task_logs_dir(case.root.join("task-logs"))
}

struct NoCreds;

impl CredentialStore for NoCreds {
    fn set(&self, _name: &str, _value: &str) -> std::result::Result<(), SecretError> {
        Ok(())
    }
    fn get(&self, _name: &str) -> std::result::Result<Option<String>, SecretError> {
        Ok(None)
    }
    fn delete(&self, _name: &str) -> std::result::Result<bool, SecretError> {
        Ok(false)
    }
}

async fn all_events(store: &Store, task_id: &str) -> Vec<LogEvent> {
    store
        .query_task_logs(task_id, &LogQuery::default())
        .await
        .unwrap()
}

fn text_of(event: &LogEvent) -> String {
    event
        .payload
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn concat_text<'a>(events: impl Iterator<Item = &'a LogEvent>) -> String {
    events.map(text_of).collect()
}

fn write_script(dir: &Path, name: &str, content: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, content).unwrap();
    format!("sh {}", shell_quote(&path.to_string_lossy()))
}

#[tokio::test]
async fn omp_json_events_are_ordered_deduped_and_complete_across_repair() {
    let script = r#"#!/bin/sh
cat >/dev/null
emit() { printf '%s\n' "$1"; }
emit '{"type":"session","version":3,"id":"s1","timestamp":"2026-01-01T00:00:00Z","cwd":"/tmp"}'
emit '{"type":"message_start","message":{"role":"assistant","content":[],"timestamp":1}}'
emit '{"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"think "}}'
emit '{"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"attempt '"$FACTORY_ATTEMPT"'"}}'
emit '{"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":"think attempt '"$FACTORY_ATTEMPT"'"}}'
emit '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":1,"delta":"Hello "}}'
emit '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":1,"delta":"attempt '"$FACTORY_ATTEMPT"'"}}'
emit '{"type":"message_update","assistantMessageEvent":{"type":"text_end","contentIndex":1,"content":"Hello attempt '"$FACTORY_ATTEMPT"'"}}'
emit '{"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"think attempt '"$FACTORY_ATTEMPT"'"},{"type":"text","text":"Hello attempt '"$FACTORY_ATTEMPT"'"},{"type":"toolCall","id":"call_read","name":"read","arguments":{"path":"README.md"}}],"stopReason":"toolUse","timestamp":1}}'
emit '{"type":"tool_execution_start","toolCallId":"call_read","toolName":"read","args":{"path":"README.md"}}'
sleep 0.05
emit '{"type":"tool_execution_end","toolCallId":"call_read","toolName":"read","result":{"content":[{"type":"text","text":"FULL-RESULT-'"$FACTORY_ATTEMPT"'"}],"details":{"lines":1}},"isError":false}'
emit '{"type":"message_start","message":{"role":"toolResult","toolCallId":"call_read","toolName":"read","content":[{"type":"text","text":"FULL-RESULT-'"$FACTORY_ATTEMPT"'"}],"isError":false,"timestamp":2}}'
emit '{"type":"message_end","message":{"role":"toolResult","toolCallId":"call_read","toolName":"read","content":[{"type":"text","text":"FULL-RESULT-'"$FACTORY_ATTEMPT"'"}],"isError":false,"timestamp":2}}'
emit '{"type":"tool_execution_start","toolCallId":"call_fail","toolName":"edit","args":{"path":"nope"}}'
emit '{"type":"tool_execution_end","toolCallId":"call_fail","toolName":"edit","result":{"content":[{"type":"text","text":"edit boom"}],"details":null},"isError":true}'
emit '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"done '"$FACTORY_ATTEMPT"'"}],"stopReason":"stop","timestamp":3}}'
if [ "$FACTORY_ATTEMPT" = "2" ]; then
  printf 'v2\n' > fixed.txt
else
  printf 'v1\n' > work-one.txt
fi
"#;
    let script_dir = tempfile::tempdir().unwrap();
    let command = write_script(script_dir.path(), "mock-omp.sh", script);
    let validation = "if [ -f fixed.txt ]; then printf 'validation passed\\n'; exit 0; else printf 'validation failed\\n'; sleep 0.05; exit 1; fi";
    let config = build_config(
        &command,
        &[validation],
        2,
        "format = \"omp-json\"\nthoughts = true\ntools = true\ntool_results = true\nvalidation = true",
    );
    let case = setup_case(&config).await;
    let task = submit(&case, "OMP events", "# Spec\nImplement OMP logging.\n").await;
    let claimed = case.store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(claimed.id, task.id);
    let done = run_claimed(&case, claimed, command_executor(&case)).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(done.attempts_used, 2);

    let events = all_events(&case.store, &task.id).await;
    assert!(events.len() > 20, "events: {}", events.len());
    assert_eq!(
        events.iter().map(|e| e.seq).collect::<Vec<_>>(),
        (1..=events.len() as i64).collect::<Vec<_>>()
    );
    assert!(events.iter().all(|e| e.timestamp.is_some()));
    assert_eq!(events.last().unwrap().kind, LogKind::TaskFinished);
    assert_eq!(events.last().unwrap().payload["outcome"], "SUCCEEDED");

    let count = |kind: LogKind| events.iter().filter(|e| e.kind == kind).count();
    assert_eq!(count(LogKind::AttemptStarted), 2);
    assert_eq!(count(LogKind::AttemptFinished), 2);
    assert_eq!(count(LogKind::ValidationStarted), 2);
    assert_eq!(count(LogKind::ValidationFinished), 2);
    assert_eq!(count(LogKind::ToolStarted), 4);
    assert_eq!(count(LogKind::ToolFinished), 2);
    assert_eq!(count(LogKind::ToolFailed), 2);

    for attempt in [1u32, 2] {
        let attempt_events: Vec<&LogEvent> = events
            .iter()
            .filter(|e| e.attempt == Some(attempt))
            .collect();
        let thinking = concat_text(attempt_events.iter().copied().filter(|e| e.kind == LogKind::AgentThinking));
        assert_eq!(thinking, format!("think attempt {attempt}"));
        let messages = concat_text(attempt_events.iter().copied().filter(|e| e.kind == LogKind::AgentMessage));
        assert_eq!(messages, format!("Hello attempt {attempt}done {attempt}"));
        let tool_results: Vec<_> = attempt_events
            .iter()
            .filter(|e| e.kind == LogKind::ToolFinished)
            .collect();
        assert_eq!(tool_results.len(), 1);
        assert_eq!(tool_results[0].payload["tool_call_id"], "call_read");
        assert_eq!(
            tool_results[0].payload["result"]["content"][0]["text"],
            format!("FULL-RESULT-{attempt}")
        );
        assert!(tool_results[0].payload["duration_ms"].is_u64());
        let failed: Vec<_> = attempt_events
            .iter()
            .filter(|e| e.kind == LogKind::ToolFailed)
            .collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].payload["tool_call_id"], "call_fail");
        assert_eq!(failed[0].payload["error"], "edit boom");

        let started = attempt_events
            .iter()
            .position(|e| e.kind == LogKind::AttemptStarted)
            .unwrap();
        let validation_started = attempt_events
            .iter()
            .position(|e| e.kind == LogKind::ValidationStarted)
            .unwrap();
        let validation_finished = attempt_events
            .iter()
            .position(|e| e.kind == LogKind::ValidationFinished)
            .unwrap();
        let finished = attempt_events
            .iter()
            .position(|e| e.kind == LogKind::AttemptFinished)
            .unwrap();
        assert!(started < validation_started);
        assert!(validation_started < validation_finished);
        assert!(validation_finished < finished);
        let validation_output = concat_text(
            attempt_events
                .iter()
                .copied()
                .filter(|e| e.kind == LogKind::ValidationOutput),
        );
        if attempt == 1 {
            assert!(validation_output.contains("validation failed"));
        } else {
            assert!(validation_output.contains("validation passed"));
        }
        let verdicts: Vec<_> = attempt_events
            .iter()
            .filter(|e| e.kind == LogKind::ValidationFinished)
            .map(|e| e.payload["verdict"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(verdicts, vec![if attempt == 1 { "FAIL" } else { "PASS" }]);
    }
    let first_finished = events
        .iter()
        .position(|e| e.kind == LogKind::AttemptFinished && e.attempt == Some(1))
        .unwrap();
    let second_started = events
        .iter()
        .position(|e| e.kind == LogKind::AttemptStarted && e.attempt == Some(2))
        .unwrap();
    assert!(first_finished < second_started);
}

#[tokio::test]
async fn validation_streams_before_completion_and_history_exceeds_preview() {
    let script = r#"#!/bin/sh
cat >/dev/null
printf 'HEAD-'
i=0
while [ $i -lt 900 ]; do printf '0123456789'; i=$((i+1)); done
printf '%s' '-TAIL'
printf 'work\n' > made.txt
"#;
    let script_dir = tempfile::tempdir().unwrap();
    let command = write_script(script_dir.path(), "long.sh", script);
    let validation = "printf 'validation-start\\n'; sleep 0.8; printf 'validation-done\\n'";
    let config = build_config(&command, &[validation], 1, "");
    let case = setup_case(&config).await;
    let task = submit(&case, "Streaming", "# Spec\nLong output.\n").await;
    let claimed = case.store.claim_next_task().await.unwrap().unwrap();
    let store = case.store.clone();
    let task_id = task.id.clone();
    let machine_path = case.root.join("absent-machine.toml");
    let task_logs = case.root.join("task-logs");
    let run = tokio::spawn(async move {
        let orch = Orchestrator::new(
            store.clone(),
            Git::new(),
            Arc::new(
                CommandExecutor::with_machine_config(Arc::new(NoCreds), machine_path)
                    .with_task_logs_dir(task_logs),
            ),
        );
        orch.run_task(claimed).await.unwrap();
        store.get_task(&task_id).await.unwrap().unwrap()
    });

    let mut observed_live_validation = false;
    for _ in 0..120 {
        let events = case
            .store
            .query_task_logs(
                &task.id,
                &LogQuery {
                    kinds: Some(vec![LogKind::ValidationOutput]),
                    ..LogQuery::default()
                },
            )
            .await
            .unwrap();
        if events
            .iter()
            .any(|e| text_of(e).contains("validation-start"))
        {
            let current = case.store.get_task(&task.id).await.unwrap().unwrap();
            if !matches!(current.state, TaskState::Terminal) {
                observed_live_validation = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let done = run.await.unwrap();
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert!(
        observed_live_validation,
        "validation output must be visible while validation is running"
    );

    let events = all_events(&case.store, &task.id).await;
    let output = concat_text(events.iter().filter(|e| e.kind == LogKind::GenericOutput));
    assert_eq!(output.len(), 9010);
    assert!(output.starts_with("HEAD-"));
    assert!(output.ends_with("-TAIL"));
    let validation_output = concat_text(
        events
            .iter()
            .filter(|e| e.kind == LogKind::ValidationOutput),
    );
    assert!(validation_output.contains("validation-start"));
    assert!(validation_output.contains("validation-done"));
    let validation_finished = events
        .iter()
        .find(|e| e.kind == LogKind::ValidationFinished)
        .unwrap();
    assert_eq!(validation_finished.payload["verdict"], "PASS");
    assert!(validation_finished.payload["duration_ms"].is_u64());
    let preview = done.executor_output_tail.as_deref().unwrap();
    assert!(preview.starts_with('…'));
    assert!(preview.ends_with("-TAIL"));
    assert!(preview.len() <= 8003);
    assert!(!preview.contains("HEAD-"));
}

fn factory(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_factory"))
        .env("FACTORY_HOME", home)
        .env_remove("FACTORY_TELEGRAM_API_BASE")
        .env_remove("TELEGRAM_API_BASE")
        .env_remove("FACTORY_TELEGRAM_API_URL")
        .env_remove("TELEGRAM_API_URL")
        .env_remove("TELEGRAM_BOT_TOKEN")
        .args(args)
        .output()
        .unwrap()
}

async fn seed_cli_task(home: &Path) -> Store {
    let store = Store::open(&home.join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(home.join("absent-machine.toml"))
        .with_credentials(Arc::new(NoCreds));
    store
        .register_project("p", "/tmp/repo", "p", "main")
        .await
        .unwrap();
    store
        .insert_task(&NewTask {
            id: "TASK-001".into(),
            project_id: "p".into(),
            title: "cli".into(),
            specification: "spec".into(),
        })
        .await
        .unwrap();
    store
}

fn event(task: &str, seq: i64, attempt: Option<u32>, kind: LogKind, payload: serde_json::Value) -> LogEvent {
    LogEvent {
        task_id: task.to_string(),
        seq,
        attempt,
        role: None,
        run: None,
        round: None,
        timestamp: Some(format!("2026-01-01T00:00:{:02}.000Z", seq)),
        kind,
        stream: None,
        payload,
    }
}

#[tokio::test]
async fn cli_logs_filters_tail_json_and_dedicated_thoughts() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let store = seed_cli_task(home).await;
    let events = vec![
        event("TASK-001", 1, Some(1), LogKind::AttemptStarted, json!({"attempt":1,"max_attempts":2})),
        event("TASK-001", 2, Some(1), LogKind::AgentThinking, json!({"text":"secret-thought"})),
        event("TASK-001", 3, Some(1), LogKind::AgentMessage, json!({"text":"ordinary-hello"})),
        event("TASK-001", 4, Some(1), LogKind::ToolStarted, json!({"tool":"read","tool_call_id":"c1","arguments":{"path":"a"}})),
        event("TASK-001", 5, Some(1), LogKind::ToolFinished, json!({"tool":"read","tool_call_id":"c1","result":{"content":[{"type":"text","text":"tool-data"}]},"duration_ms":5})),
        event("TASK-001", 6, Some(1), LogKind::ValidationStarted, json!({"command":"cargo test"})),
        event("TASK-001", 7, Some(1), LogKind::ValidationOutput, json!({"text":"validation-output-text"})),
        event("TASK-001", 8, Some(1), LogKind::ValidationFinished, json!({"command":"cargo test","verdict":"PASS","exit_code":0,"duration_ms":10})),
        event("TASK-001", 9, Some(2), LogKind::AttemptStarted, json!({"attempt":2,"max_attempts":2})),
        event("TASK-001", 10, Some(2), LogKind::AgentMessage, json!({"text":"second-attempt-hello"})),
        event("TASK-001", 11, Some(2), LogKind::TaskFinished, json!({"outcome":"SUCCEEDED","state":"completed"})),
    ];
    store.append_log_events(&events).await.unwrap();
    store
        .insert_task(&NewTask {
            id: "TASK-002".into(),
            project_id: "p".into(),
            title: "empty thoughts".into(),
            specification: "spec".into(),
        })
        .await
        .unwrap();

    let logs = factory(home, &["logs", "TASK-001"]);
    assert!(logs.status.success(), "{}", String::from_utf8_lossy(&logs.stderr));
    let text = String::from_utf8_lossy(&logs.stdout);
    assert!(text.contains("ordinary-hello"), "{text}");
    assert!(text.contains("tool-data"), "{text}");
    assert!(text.contains("validation-output-text"), "{text}");
    assert!(text.contains("second-attempt-hello"), "{text}");
    assert!(!text.contains("secret-thought"), "{text}");
    assert!(text.contains("2026-01-01T00:00:03.000Z"), "{text}");

    let thoughts = factory(home, &["logs-thoughts", "TASK-001"]);
    assert!(thoughts.status.success(), "{}", String::from_utf8_lossy(&thoughts.stderr));
    let thoughts_text = String::from_utf8_lossy(&thoughts.stdout);
    assert!(thoughts_text.contains("secret-thought"), "{thoughts_text}");
    assert!(!thoughts_text.contains("ordinary-hello"), "{thoughts_text}");

    let empty_thoughts = factory(home, &["logs-thoughts", "TASK-002"]);
    assert!(empty_thoughts.status.success());
    assert!(String::from_utf8_lossy(&empty_thoughts.stderr).contains("no thinking logs"));
    assert!(empty_thoughts.stdout.is_empty());

    let attempt2 = factory(home, &["logs", "TASK-001", "--attempt", "2"]);
    let text = String::from_utf8_lossy(&attempt2.stdout);
    assert!(text.contains("second-attempt-hello"), "{text}");
    assert!(!text.contains("ordinary-hello"), "{text}");
    assert!(!text.contains("tool-data"), "{text}");

    let tools = factory(home, &["logs", "TASK-001", "--only", "tools"]);
    let text = String::from_utf8_lossy(&tools.stdout);
    assert!(text.contains("tool-data"), "{text}");
    assert!(!text.contains("ordinary-hello"), "{text}");
    assert!(!text.contains("validation-output-text"), "{text}");

    let validation = factory(home, &["logs", "TASK-001", "--only", "validation"]);
    let text = String::from_utf8_lossy(&validation.stdout);
    assert!(text.contains("validation-output-text"), "{text}");
    assert!(!text.contains("ordinary-hello"), "{text}");
    assert!(!text.contains("tool-data"), "{text}");

    let tail = factory(home, &["logs", "TASK-001", "--tail", "1"]);
    let text = String::from_utf8_lossy(&tail.stdout);
    assert!(text.contains("task_finished"), "{text}");
    assert!(text.contains("SUCCEEDED"), "{text}");
    assert!(!text.contains("ordinary-hello"), "{text}");

    let json_out = factory(home, &["logs", "TASK-001", "--json"]);
    assert!(json_out.status.success(), "{}", String::from_utf8_lossy(&json_out.stderr));
    let parsed: Vec<serde_json::Value> = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed.len(), 10);
    assert!(parsed.iter().all(|e| e["kind"] != "agent_thinking"));
    assert_eq!(parsed[0]["seq"], 1);
    assert_eq!(parsed[0]["kind"], "attempt_started");
    assert_eq!(parsed[0]["payload"]["attempt"], 1);
    assert_eq!(parsed[0]["attempt"], 1);
    assert!(parsed[0]["timestamp"].is_string());

    let attempt_json = factory(home, &["logs", "TASK-001", "--attempt", "2", "--json"]);
    let parsed: Vec<serde_json::Value> = serde_json::from_slice(&attempt_json.stdout).unwrap();
    assert_eq!(parsed.len(), 3);
    assert!(parsed.iter().all(|e| e["attempt"] == 2));

    let rejected = factory(home, &["logs", "TASK-001", "--only", "thinking"]);
    assert_eq!(rejected.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("logs-thoughts"));
}

#[tokio::test]
async fn legacy_log_migration_is_idempotent_and_cli_visible() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let store = seed_cli_task(home).await;
    let logs_dir = home.join("logs").join("tasks");
    std::fs::create_dir_all(&logs_dir).unwrap();
    let legacy_file = logs_dir.join("TASK-001.log");
    let content = "legacy line one\nlegacy line two\n";
    std::fs::write(&legacy_file, content).unwrap();

    assert_eq!(store.migrate_legacy_logs(&logs_dir).await.unwrap(), 1);
    assert_eq!(store.migrate_legacy_logs(&logs_dir).await.unwrap(), 0);
    assert_eq!(std::fs::read_to_string(&legacy_file).unwrap(), content);

    let events = all_events(&store, "TASK-001").await;
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.kind, LogKind::GenericOutput);
    assert_eq!(event.stream.as_deref(), Some("legacy"));
    assert_eq!(event.timestamp, None);
    assert_eq!(event.attempt, None);
    assert_eq!(text_of(event), content);
    assert_eq!(event.payload["legacy"], true);
    assert_eq!(event.seq, 1);

    // Reopening and migrating again never duplicates content.
    let reopened = Store::open(&home.join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(home.join("absent-machine.toml"))
        .with_credentials(Arc::new(NoCreds));
    assert_eq!(reopened.migrate_legacy_logs(&logs_dir).await.unwrap(), 0);
    assert_eq!(all_events(&reopened, "TASK-001").await.len(), 1);

    let cli = factory(home, &["logs", "TASK-001"]);
    assert!(cli.status.success(), "{}", String::from_utf8_lossy(&cli.stderr));
    let output = String::from_utf8_lossy(&cli.stdout);
    assert!(output.contains("legacy line one"), "{output}");
    assert!(output.contains("legacy line two"), "{output}");
    assert!(output.contains("stream=legacy"), "{output}");

    // Unknown-task files are skipped and preserved.
    let unknown = logs_dir.join("TASK-UNKNOWN.log");
    std::fs::write(&unknown, "unknown\n").unwrap();
    assert_eq!(reopened.migrate_legacy_logs(&logs_dir).await.unwrap(), 0);
    assert!(unknown.exists());

    // A fresh startup migration through the CLI is also visible without duplicates.
    let tmp2 = tempfile::tempdir().unwrap();
    let home2 = tmp2.path();
    let store2 = seed_cli_task(home2).await;
    std::fs::write(
        home2.join("config.toml"),
        "[secrets]\nbackend = \"env\"\n",
    )
    .unwrap();
    let logs2 = home2.join("logs").join("tasks");
    std::fs::create_dir_all(&logs2).unwrap();
    std::fs::write(logs2.join("TASK-001.log"), "startup legacy\n").unwrap();
    drop(store2);
    for _ in 0..2 {
        let cli = factory(home2, &["logs", "TASK-001"]);
        assert!(cli.status.success(), "{}", String::from_utf8_lossy(&cli.stderr));
        let output = String::from_utf8_lossy(&cli.stdout);
        assert_eq!(output.matches("startup legacy").count(), 1, "{output}");
    }
}

struct FixedCreds(String);

impl CredentialStore for FixedCreds {
    fn set(&self, _name: &str, _value: &str) -> std::result::Result<(), SecretError> {
        Ok(())
    }
    fn get(&self, _name: &str) -> std::result::Result<Option<String>, SecretError> {
        Ok(Some(self.0.clone()))
    }
    fn delete(&self, _name: &str) -> std::result::Result<bool, SecretError> {
        Ok(false)
    }
}

#[tokio::test]
async fn secrets_are_redacted_across_chunks_in_storage_validation_and_cli() {
    let script = r#"#!/bin/sh
cat >/dev/null
printf 'before split-'
sleep 0.1
printf 'secret after'
printf 'work\n' > made.txt
"#;
    let script_dir = tempfile::tempdir().unwrap();
    let command = write_script(script_dir.path(), "secrets.sh", script);
    let validation = "printf 'val split-'; sleep 0.1; printf 'secret end'";
    let config = build_config(&command, &[validation], 1, "");
    let case = setup_case(&config).await;
    let secret_name = format!("FACTORY_LOG_TEST_SECRET_{}", std::process::id());
    let machine_config = case.root.join("machine.toml");
    std::fs::write(
        &machine_config,
        format!("[secrets]\ninject = [\"{secret_name}\"]\n"),
    )
    .unwrap();
    let executor = CommandExecutor::with_machine_config(
        Arc::new(FixedCreds("split-secret".to_string())),
        machine_config,
    )
    .with_task_logs_dir(case.root.join("task-logs"));
    let task = submit(&case, "Redaction", "# Spec\nSecret redaction.\n").await;
    let claimed = case.store.claim_next_task().await.unwrap().unwrap();
    let done = run_claimed(&case, claimed, executor).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));

    let events = all_events(&case.store, &task.id).await;
    let serialized = events
        .iter()
        .map(|e| e.payload.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!serialized.contains("split-secret"), "{serialized}");
    let generic = concat_text(events.iter().filter(|e| e.kind == LogKind::GenericOutput));
    assert_eq!(generic, "before [REDACTED] after");
    let validation = concat_text(
        events
            .iter()
            .filter(|e| e.kind == LogKind::ValidationOutput),
    );
    assert_eq!(validation, "val [REDACTED] end");
    let preview = done.executor_output_tail.as_deref().unwrap();
    assert!(!preview.contains("split-secret"), "{preview}");
    assert!(preview.contains("[REDACTED]"), "{preview}");

    let logs = factory(&case.root, &["logs", &task.id]);
    assert!(logs.status.success(), "{}", String::from_utf8_lossy(&logs.stderr));
    let text = String::from_utf8_lossy(&logs.stdout);
    assert!(!text.contains("split-secret"), "{text}");
    assert!(text.contains("[REDACTED]"), "{text}");
    let logs_json = factory(&case.root, &["logs", &task.id, "--json"]);
    let text = String::from_utf8_lossy(&logs_json.stdout);
    assert!(!text.contains("split-secret"), "{text}");
    let shown = factory(&case.root, &["show", &task.id, "--json"]);
    let text = String::from_utf8_lossy(&shown.stdout);
    assert!(!text.contains("split-secret"), "{text}");
    assert!(text.contains("[REDACTED]"), "{text}");
}

#[tokio::test]
async fn success_log_is_written_inside_owned_finalization() {
    let case = setup_case(&build_config(
        "cat >/dev/null; echo done > done.txt",
        &[],
        1,
        "",
    ))
    .await;
    let task = submit(&case, "Atomic log", "# Spec\nAtomic log.\n").await;
    let claimed = case.store.claim_next_task().await.unwrap().unwrap();
    // Only the finalization transaction can see the intermediate `completed`
    // state. A reporter write before or after it would see running or terminal.
    sqlx::query("CREATE TABLE observed_finish (state TEXT NOT NULL)")
        .execute(case.store.pool())
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER observe_finish AFTER INSERT ON task_log_events
         WHEN NEW.kind = 'task_finished' BEGIN
             INSERT INTO observed_finish SELECT state FROM tasks WHERE id = NEW.task_id;
         END",
    )
    .execute(case.store.pool())
    .await
    .unwrap();

    let done = run_claimed(&case, claimed, command_executor(&case)).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    let observed: Vec<String> = sqlx::query_scalar("SELECT state FROM observed_finish")
        .fetch_all(case.store.pool())
        .await
        .unwrap();
    assert_eq!(observed, ["completed"]);
    let logs = all_events(&case.store, &task.id).await;
    let last = logs.last().unwrap();
    assert_eq!(last.kind, LogKind::TaskFinished);
    assert_eq!(last.attempt, Some(1));
    assert_eq!(last.payload["commit"].as_str(), done.commit.as_deref());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_follow_streams_before_completion_and_drains_terminal_events() {
    let script = r#"#!/bin/sh
cat >/dev/null
emit() { printf '%s\n' "$1"; }
emit '{"type":"session","version":3,"id":"s1","timestamp":"t","cwd":"/tmp"}'
emit '{"type":"message_start","message":{"role":"assistant","content":[],"timestamp":1}}'
emit '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"first-progress"}}'
sleep 0.8
emit '{"type":"message_update","assistantMessageEvent":{"type":"text_end","contentIndex":0,"content":"first-progress"}}'
emit '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"first-progress"}],"stopReason":"stop","timestamp":1}}'
printf 'fixed\n' > fixed.txt
"#;
    let script_dir = tempfile::tempdir().unwrap();
    let command = write_script(script_dir.path(), "follow.sh", script);
    let config = build_config(
        &command,
        &["printf 'val-progress\\n'; sleep 0.2; exit 0"],
        1,
        "format = \"omp-json\"\nthoughts = true\ntools = true\ntool_results = true\nvalidation = true",
    );
    let case = setup_case(&config).await;
    let task = submit(&case, "Follow", "# Spec\nFollow streaming.\n").await;
    let claimed = case.store.claim_next_task().await.unwrap().unwrap();

    // Pre-existing structured event must be displayed as follow history.
    case.store
        .append_log_events(&[event(
            &task.id,
            1,
            Some(1),
            LogKind::GenericOutput,
            json!({"text":"existing-history"}),
        )])
        .await
        .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_factory"))
        .env("FACTORY_HOME", &case.root)
        .args(["logs", &task.id, "--follow"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (line_tx, line_rx) = std::sync::mpsc::channel::<String>();
    let reader = std::thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(std::result::Result::ok) {
            if line_tx.send(line).is_err() {
                break;
            }
        }
    });

    // Allow the follow command to read and display existing history.
    std::thread::sleep(Duration::from_millis(200));
    let done_flag = Arc::new(AtomicBool::new(false));
    let store = case.store.clone();
    let flag = done_flag.clone();
    let machine_path = case.root.join("absent-machine.toml");
    let task_logs = case.root.join("task-logs");
    let run = tokio::spawn(async move {
        let orch = Orchestrator::new(
            store.clone(),
            Git::new(),
            Arc::new(
                CommandExecutor::with_machine_config(Arc::new(NoCreds), machine_path)
                    .with_task_logs_dir(task_logs),
            ),
        );
        orch.run_task(claimed).await.unwrap();
        flag.store(true, Ordering::SeqCst);
    });

    let mut lines = Vec::new();
    let mut saw_live_progress = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match line_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => {
                if line.contains("first-progress") && !done_flag.load(Ordering::SeqCst) {
                    saw_live_progress = true;
                }
                lines.push(line);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let status = child.wait().unwrap();
    reader.join().unwrap();
    run.await.unwrap();
    let output = lines.join("\n");
    assert!(status.success(), "follow failed: {output}");
    assert!(output.contains("existing-history"), "{output}");
    assert!(output.contains("first-progress"), "{output}");
    assert!(output.contains("val-progress"), "{output}");
    assert_eq!(output.matches("[task_finished]").count(), 1, "{output}");
    assert!(output.contains("SUCCEEDED"), "{output}");
    assert!(
        saw_live_progress,
        "progress must display before executor completion: {output}"
    );
    // Deltas plus final completed message must not duplicate content.
    assert_eq!(output.matches("first-progress").count(), 1, "{output}");
}

#[tokio::test]
async fn discard_removes_task_log_events_without_affecting_other_tasks() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(&tmp.path().join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(tmp.path().join("absent-machine.toml"))
        .with_credentials(Arc::new(NoCreds));
    store
        .register_project("p", "/tmp/repo-nonexistent", "p", "main")
        .await
        .unwrap();
    for id in ["TASK-001", "TASK-002"] {
        store
            .insert_task(&NewTask {
                id: id.into(),
                project_id: "p".into(),
                title: "discard".into(),
                specification: "spec".into(),
            })
            .await
            .unwrap();
    }
    for id in ["TASK-001", "TASK-002"] {
        let reporter = LogReporter::start(store.clone(), id).await.unwrap();
        reporter
            .emit(
                LogKind::GenericOutput,
                Some("stdout"),
                json!({"text": format!("log-{id}")}),
            )
            .await
            .unwrap();
        reporter.finish().await.unwrap();
    }
    assert_eq!(all_events(&store, "TASK-001").await.len(), 1);
    assert_eq!(all_events(&store, "TASK-002").await.len(), 1);

    lifecycle::discard(&store, "TASK-001").await.unwrap();
    assert!(store.get_task("TASK-001").await.unwrap().is_none());
    assert!(all_events(&store, "TASK-001").await.is_empty());
    let remaining = all_events(&store, "TASK-002").await;
    assert_eq!(remaining.len(), 1);
    assert_eq!(text_of(&remaining[0]), "log-TASK-002");
}

fn mcp_tool_json(response: &serde_json::Value) -> serde_json::Value {
    if let Some(structured) = response
        .get("result")
        .and_then(|r| r.get("structuredContent"))
    {
        if !structured.is_null() {
            return structured.clone();
        }
    }
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("tool result content text");
    serde_json::from_str(text).expect("tool result JSON")
}

#[test]
fn mcp_get_task_logs_paginates_filters_and_exposes_thinking() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let store = runtime.block_on(async {
        let store = seed_cli_task(home).await;
        let events = vec![
            event("TASK-001", 1, Some(1), LogKind::AgentThinking, json!({"text":"mcp-thought"})),
            event("TASK-001", 2, Some(1), LogKind::ToolStarted, json!({"tool":"read","arguments":{"path":"a"}})),
            event("TASK-001", 3, Some(1), LogKind::ToolFinished, json!({"tool":"read","result":{"content":[{"type":"text","text":"tool-result"}]}})),
            event("TASK-001", 4, Some(1), LogKind::ValidationFinished, json!({"command":"cargo test","verdict":"PASS","exit_code":0})),
            event("TASK-001", 5, Some(2), LogKind::AgentMessage, json!({"text":"retry message"})),
            event("TASK-001", 6, Some(2), LogKind::TaskFinished, json!({"outcome":"SUCCEEDED"})),
        ];
        store.append_log_events(&events).await.unwrap();
        store
    });
    drop(store);

    let requests = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_task_logs","arguments":{"task_id":"TASK-001","after_seq":0,"limit":2,"include_thinking":true}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"get_task_logs","arguments":{"task_id":"TASK-001","after_seq":4,"limit":2,"include_thinking":true}}}),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"get_task_logs","arguments":{"task_id":"TASK-001","category":"tools"}}}),
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"get_task_logs","arguments":{"task_id":"TASK-001","category":"thinking"}}}),
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"get_task_logs","arguments":{"task_id":"TASK-001","attempt":2}}}),
        json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"get_task_logs","arguments":{"task_id":"TASK-001","limit":2}}}),
    ];
    let mut child = Command::new(env!("CARGO_BIN_EXE_factory"))
        .env("FACTORY_HOME", home)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().unwrap();
        for request in &requests {
            writeln!(stdin, "{request}").unwrap();
        }
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let mut responses = std::collections::HashMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
            if let Some(id) = value.get("id").and_then(|v| v.as_i64()) {
                responses.insert(id, value);
            }
        }
    }
    let tools = responses[&2]["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "get_task_logs"));

    let page1 = mcp_tool_json(&responses[&3]);
    assert_eq!(page1["events"].as_array().unwrap().len(), 2);
    assert_eq!(page1["next_seq"], 2);
    assert_eq!(page1["has_more"], true);
    assert_eq!(page1["events"][0]["seq"], 1);

    let page2 = mcp_tool_json(&responses[&4]);
    let seqs: Vec<i64> = page2["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["seq"].as_i64().unwrap())
        .collect();
    assert_eq!(seqs, vec![5, 6]);
    assert_eq!(page2["next_seq"], 6);
    assert_eq!(page2["has_more"], false);

    let tools_only = mcp_tool_json(&responses[&5]);
    let kinds: Vec<&str> = tools_only["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, vec!["tool_started", "tool_finished"]);

    let thinking = mcp_tool_json(&responses[&6]);
    assert_eq!(thinking["events"].as_array().unwrap().len(), 1);
    assert_eq!(thinking["events"][0]["kind"], "agent_thinking");
    assert_eq!(thinking["events"][0]["payload"]["text"], "mcp-thought");

    let attempt2 = mcp_tool_json(&responses[&7]);
    let seqs: Vec<i64> = attempt2["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["seq"].as_i64().unwrap())
        .collect();
    assert_eq!(seqs, vec![5, 6]);

    // Default unfiltered pagination retrieves complete history including thinking.
    let default_history = mcp_tool_json(&responses[&8]);
    assert_eq!(default_history["events"].as_array().unwrap().len(), 2);
    assert_eq!(default_history["events"][0]["seq"], 1);
    assert_eq!(default_history["next_seq"], 2);
    assert_eq!(default_history["has_more"], true);
}

#[tokio::test]
async fn manual_retry_preserves_logs_and_continues_sequence_numbers() {
    let script = "#!/bin/sh\ncat >/dev/null\nprintf 'retry-run\\n'\nprintf 'work\\n' > work.txt\n";
    let script_dir = tempfile::tempdir().unwrap();
    let command = write_script(script_dir.path(), "retry.sh", script);
    let config = build_config(&command, &["test -f ALLOW_PASS"], 1, "");
    let case = setup_case(&config).await;
    // Point validation at a marker outside the worktree by substituting a
    // real absolute path into the generated config.
    let marker = case.root.join("allow-pass");
    let validation = format!("test -f {}", shell_quote(&marker.to_string_lossy()));
    let config_path = case.repo.join(".factory/config.toml");
    let updated = std::fs::read_to_string(&config_path)
        .unwrap()
        .replace("\"test -f ALLOW_PASS\"", &format!("{validation:?}"));
    std::fs::write(&config_path, updated).unwrap();

    let task = submit(&case, "Retry logs", "# Spec\nRetry.\n").await;
    let claimed = case.store.claim_next_task().await.unwrap().unwrap();
    let failed = run_claimed(&case, claimed, command_executor(&case)).await;
    assert_eq!(failed.outcome.as_deref(), Some("EXHAUSTED"));
    let before = all_events(&case.store, &task.id).await;
    assert!(!before.is_empty());
    assert_eq!(before.last().unwrap().kind, LogKind::TaskFinished);
    assert_eq!(before.last().unwrap().payload["outcome"], "EXHAUSTED");

    lifecycle::retry(&case.store, &task.id).await.unwrap();
    std::fs::write(&marker, "ok").unwrap();
    let claimed = case.store.claim_next_task().await.unwrap().unwrap();
    let done = run_claimed(&case, claimed, command_executor(&case)).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));

    let after = all_events(&case.store, &task.id).await;
    assert!(after.len() > before.len());
    assert_eq!(
        after.iter().map(|e| e.seq).collect::<Vec<_>>(),
        (1..=after.len() as i64).collect::<Vec<_>>()
    );
    assert_eq!(after[..before.len()].len(), before.len());
    for (old, new) in before.iter().zip(after.iter()) {
        assert_eq!(old.seq, new.seq);
        assert_eq!(old.kind, new.kind);
        assert_eq!(old.payload, new.payload);
    }
    assert_eq!(after.last().unwrap().kind, LogKind::TaskFinished);
    assert_eq!(after.last().unwrap().payload["outcome"], "SUCCEEDED");
    assert_eq!(
        after
            .iter()
            .filter(|e| e.kind == LogKind::AttemptStarted)
            .count(),
        2
    );
}

#[tokio::test]
async fn legacy_config_without_logging_section_keeps_plain_text_events() {
    let script = "#!/bin/sh\ncat >/dev/null\nprintf 'plain-text-output'\nprintf 'work\\n' > made.txt\n";
    let script_dir = tempfile::tempdir().unwrap();
    let command = write_script(script_dir.path(), "plain.sh", script);
    let config = build_config(&command, &[], 1, "");
    let case = setup_case(&config).await;
    let task = submit(&case, "Plain", "# Spec\nPlain text.\n").await;
    let claimed = case.store.claim_next_task().await.unwrap().unwrap();
    let done = run_claimed(&case, claimed, command_executor(&case)).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    let events = all_events(&case.store, &task.id).await;
    assert!(events
        .iter()
        .any(|e| e.kind == LogKind::GenericOutput && text_of(e) == "plain-text-output"));
    assert!(events
        .iter()
        .all(|e| e.kind != LogKind::ValidationStarted));

    // Missing [logging] section and custom plain-text executor parse and run.
    let parsed = ProjectConfig::load(&case.repo).unwrap();
    assert_eq!(parsed.logging.format, factory::config::LoggingFormat::Text);
}

#[tokio::test]
async fn task_009_structured_tool_result_with_permission_source_succeeds() {
    let script = r#"#!/bin/sh
spec=$(cat)
case "$1" in
  --start=*)
    dir=${1#--start=}
    mkdir -p "$dir"
    printf 'SESSION\n%s\n' "$spec" > "$dir/conv.session"
    ;;
  --resume=*)
    path=${1#--resume=}
    test -f "$path" || exit 9
    printf 'RESUME\n%s\n' "$spec" >> "$path"
    ;;
  *)
    echo "unexpected args: $*" >&2
    exit 8
    ;;
esac
emit() { printf '%s\n' "$1"; }
emit '{"type":"session","version":3,"id":"s1","timestamp":"t","cwd":"/tmp"}'
emit '{"type":"message_start","message":{"role":"assistant","content":[],"timestamp":1}}'
emit '{"type":"tool_execution_start","toolCallId":"call_read","toolName":"read","args":{"path":"src/executor.rs"}}'
emit '{"type":"tool_execution_end","toolCallId":"call_read","toolName":"read","result":{"content":[{"type":"text","text":"lower.contains(\"operation not permitted\")"}],"details":null},"isError":false}'
emit '{"type":"tool_execution_end","toolCallId":"call_deny","toolName":"read","result":{"content":[{"type":"text","text":"(deny file-write*) Permission denied"}],"details":null},"isError":false}'
emit '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"implemented"}],"stopReason":"stop","timestamp":2}}'
printf 'Operation not permitted\n' >&2
printf 'impl\n' > impl.txt
"#;
    let script_dir = tempfile::tempdir().unwrap();
    let command = write_script(script_dir.path(), "task-009-agent.sh", script);
    let config = format!(
        r#"
[project]
name = "{{NAME}}"
base_branch = "main"

[executor]
command = {command:?}
timeout_seconds = 30
max_attempts = 2

[executor.session]
mode = "persistent"
start_args = '--start="$FACTORY_SESSION_DIR"'
resume_args = '--resume="$FACTORY_SESSION_PATH"'

[validation]
commands = ["test -f impl.txt"]
timeout_seconds = 10

[permissions]
allow = ["file_write", "network", "subprocess"]

[logging]
format = "omp-json"
thoughts = true
tools = true
tool_results = true
validation = true
"#
    );
    let case = setup_case(&config).await;
    let task = submit(&case, "TASK-009 regression", "# Spec\nRead sandbox source.\n").await;
    let claimed = case.store.claim_next_task().await.unwrap().unwrap();
    let done = run_claimed(&case, claimed, command_executor(&case)).await;

    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(done.failure_stage, None);
    assert_eq!(done.attempts_used, 1);
    let session = done.session_id.clone().expect("session persisted");
    assert!(Path::new(&session).exists());

    let report: serde_json::Value =
        serde_json::from_str(done.validation_json.as_deref().unwrap()).unwrap();
    assert_eq!(report["verdict"], "PASS");
    assert_eq!(report["results"][0]["command"], "test -f impl.txt");

    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].validation_verdict.as_deref(), Some("PASS"));
    assert!(!attempts[0].permission_denied);
    assert_eq!(attempts[0].exit_code, Some(0));
    assert_eq!(attempts[0].session_id.as_deref(), Some(session.as_str()));

    let events = all_events(&case.store, &task.id).await;
    let tool_result = events
        .iter()
        .find(|e| e.kind == LogKind::ToolFinished && e.payload["tool_call_id"] == "call_read")
        .expect("structured tool result logged");
    assert_eq!(
        tool_result.payload["result"]["content"][0]["text"],
        "lower.contains(\"operation not permitted\")"
    );
    let deny_result = events
        .iter()
        .find(|e| e.kind == LogKind::ToolFinished && e.payload["tool_call_id"] == "call_deny")
        .expect("denial source logged");
    assert_eq!(
        deny_result.payload["result"]["content"][0]["text"],
        "(deny file-write*) Permission denied"
    );
    let stderr = concat_text(
        events
            .iter()
            .filter(|e| e.kind == LogKind::GenericOutput && e.stream.as_deref() == Some("stderr")),
    );
    assert!(stderr.contains("Operation not permitted"), "{stderr}");
    assert!(events.iter().any(|e| {
        e.kind == LogKind::TaskFinished && e.payload["outcome"] == "SUCCEEDED"
    }));
    assert!(
        !events
            .iter()
            .any(|e| serde_json::to_string(&e.payload).unwrap().contains("permission_enforcement")),
        "new execution events must not report output-derived permission failures"
    );
    let task_events = case.store.task_events(&task.id).await.unwrap();
    let finished = task_events
        .iter()
        .find(|e| e.kind == "executor_finished")
        .unwrap();
    assert!(!finished
        .detail
        .as_deref()
        .unwrap_or("")
        .contains("permission_denied"));

    let logs = factory(&case.root, &["logs", &task.id]);
    assert!(logs.status.success(), "{}", String::from_utf8_lossy(&logs.stderr));
    let logs_text = String::from_utf8_lossy(&logs.stdout);
    assert!(logs_text.contains("operation not permitted"), "{logs_text}");
    assert!(logs_text.contains("(deny file-write*)"), "{logs_text}");
}

#[tokio::test]
async fn advisor_review_logs_carry_role_run_round_and_attempt_and_filter_chronologically() {
    let script_dir = tempfile::tempdir().unwrap();
    let impl_path = script_dir.path().join("advisor-impl.sh");
    std::fs::write(
        &impl_path,
        "#!/bin/sh\ncat >/dev/null\nprintf 'impl attempt %s\\n' \"$FACTORY_ATTEMPT\" | tee work.txt\n",
    )
    .unwrap();
    let impl_command = format!("/bin/sh {}", shell_quote(&impl_path.to_string_lossy()));
    let validation_path = script_dir.path().join("attempt-gate.sh");
    std::fs::write(
        &validation_path,
        r#"#!/bin/sh
dir=$(dirname "$0")
count_file="$dir/validation-count"
n=0
[ -f "$count_file" ] && n=$(cat "$count_file")
n=$((n+1))
echo "$n" > "$count_file"
if [ "$n" = "1" ] || [ "$n" = "4" ]; then
  echo "validation failure on attempt $n"
  exit 1
fi
echo "validation pass on attempt $n"
exit 0
"#,
    )
    .unwrap();
    let validation = format!("/bin/sh {}", shell_quote(&validation_path.to_string_lossy()));
    let review_path = script_dir.path().join("advisor-review.sh");
    std::fs::write(
        &review_path,
        r#"#!/bin/sh
if [ "$FACTORY_ADVISOR_ROUND" = "1" ]; then
  escaped='{\"verdict\":\"blockers\",\"findings\":[{\"basis\":\"requirement\",\"statement\":\"First blocker\",\"requirement\":\"Req 1\",\"evidence\":\"work.txt lacks guard\",\"location\":\"work.txt:1\",\"consequence\":\"unsafe\",\"expected\":\"guard present\"}]}'
elif [ "$FACTORY_ADVISOR_ROUND" = "2" ]; then
  escaped='{\"verdict\":\"blockers\",\"decisions\":[{\"id\":\"F1\",\"decision\":\"unresolved\",\"reason\":\"not fixed yet\"}],\"regressions\":[]}'
else
  escaped='{\"verdict\":\"approve\",\"decisions\":[{\"id\":\"F1\",\"decision\":\"resolved\",\"reason\":\"fixed in attempt 4 repair\"}],\"regressions\":[]}'
fi
printf '{"type":"tool_execution_start","toolCallId":"adv-read","toolName":"read","args":{"path":"work.txt"}}\n'
printf '{"type":"tool_execution_end","toolCallId":"adv-read","toolName":"read","result":{"content":[{"type":"text","text":"advisor tool result"}],"details":null},"isError":false}\n'
printf '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"%s"}],"stopReason":"stop","timestamp":1}}\n' "$escaped"
"#,
    )
    .unwrap();
    let review = format!("/bin/sh {}", shell_quote(&review_path.to_string_lossy()));
    let config = format!(
        r#"
[project]
name = "{{NAME}}"
base_branch = "main"
default_executor = "impl"

[executors.impl]
command = {impl_command:?}
timeout_seconds = 30
max_attempts = 5

[validation]
commands = [{validation:?}]
timeout_seconds = 10

[permissions]
allow = ["file_write", "network", "subprocess"]

[logging]
format = "omp-json"
thoughts = true
tools = true
tool_results = true
validation = true

[advisor]
executor = "review"
max_rounds = 3
strict = false
"#
    );
    let case = setup_case(&config).await;
    let machine = format!(
        "[executors.review]\ncommand = {review:?}\ntimeout_seconds = 30\nmax_attempts = 1\n"
    );
    std::fs::write(case.root.join("absent-machine.toml"), machine).unwrap();
    let task = submit(&case, "Advisor logs", "# Spec\nAdvisor log ordering.\n").await;
    let claimed = case.store.claim_next_task().await.unwrap().unwrap();
    let done = run_claimed(&case, claimed, command_executor(&case)).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"), "{:?}", done.failure_detail);
    assert_eq!(done.attempts_used, 5);

    let events = all_events(&case.store, &task.id).await;
    assert_eq!(
        events.iter().map(|e| e.seq).collect::<Vec<_>>(),
        (1..=events.len() as i64).collect::<Vec<_>>()
    );
    let advisor_events: Vec<&LogEvent> = events
        .iter()
        .filter(|e| e.role == Some(LogRole::Advisor))
        .collect();
    assert!(!advisor_events.is_empty());
    assert!(advisor_events.iter().all(|e| e.run == Some(1)));
    let started: Vec<&LogEvent> = advisor_events
        .iter()
        .copied()
        .filter(|e| e.kind == LogKind::ReviewStarted)
        .collect();
    assert_eq!(started.len(), 3);
    assert_eq!(
        started
            .iter()
            .map(|e| (e.attempt, e.round))
            .collect::<Vec<_>>(),
        vec![(Some(2), Some(1)), (Some(3), Some(2)), (Some(5), Some(3))]
    );
    let finished: Vec<&LogEvent> = advisor_events
        .iter()
        .copied()
        .filter(|e| e.kind == LogKind::ReviewFinished)
        .collect();
    assert_eq!(finished.len(), 3);
    assert_eq!(finished[0].payload["round"], 1);
    assert_eq!(finished[0].payload["verdict"], "blockers");
    assert_eq!(finished[1].payload["round"], 2);
    assert_eq!(finished[2].payload["verdict"], "approve");
    assert!(advisor_events
        .iter()
        .any(|e| e.kind == LogKind::FindingCreated
            && e.round == Some(1)
            && e.payload["id"] == "F1"));
    assert!(advisor_events
        .iter()
        .any(|e| e.kind == LogKind::FindingRejected
            && e.round == Some(2)
            && e.payload["id"] == "F1"
            && e.payload["reason"] == "not fixed yet"));
    assert!(advisor_events
        .iter()
        .any(|e| e.kind == LogKind::FindingResolved
            && e.round == Some(3)
            && e.payload["id"] == "F1"));
    // Reviewer tools and messages carry the advisor role, attempt, run and round.
    let advisor_tool = advisor_events
        .iter()
        .find(|e| e.kind == LogKind::ToolStarted && e.round == Some(2))
        .expect("advisor tool event");
    assert_eq!(advisor_tool.attempt, Some(3));
    assert_eq!(advisor_tool.role, Some(LogRole::Advisor));
    assert_eq!(advisor_tool.payload["tool"], "read");
    let advisor_message = advisor_events
        .iter()
        .find(|e| e.kind == LogKind::AgentMessage && e.round == Some(2))
        .expect("advisor agent message");
    assert!(advisor_message.payload["text"]
        .as_str()
        .unwrap()
        .contains("not fixed yet"));
    // Round 2 selects attempt 3's review and nothing else.
    let round2: Vec<&LogEvent> = events
        .iter()
        .filter(|e| e.round == Some(2))
        .collect();
    assert!(!round2.is_empty());
    assert!(round2
        .iter()
        .all(|e| e.attempt == Some(3) && e.role == Some(LogRole::Advisor)));
    assert!(round2.iter().any(|e| e.kind == LogKind::ReviewFinished));
    // Intervening validation failures on attempt 4 sit between round 2 and round 3.
    let round2_finished = events
        .iter()
        .position(|e| e.kind == LogKind::ReviewFinished && e.round == Some(2))
        .expect("round 2 finished event");
    let attempt4_validation_failed = events
        .iter()
        .position(|e| {
            e.kind == LogKind::ValidationFinished
                && e.attempt == Some(4)
                && e.payload["verdict"] == "FAIL"
        })
        .expect("attempt 4 validation failure event");
    let round3_started = events
        .iter()
        .position(|e| e.kind == LogKind::ReviewStarted && e.round == Some(3))
        .expect("round 3 started event");
    assert!(round2_finished < attempt4_validation_failed);
    assert!(attempt4_validation_failed < round3_started);
    let executor_events: Vec<&LogEvent> = events
        .iter()
        .filter(|e| e.role == Some(LogRole::Executor))
        .collect();
    assert!(!executor_events.is_empty());
    assert!(executor_events.iter().all(|e| e.round.is_none() && e.run == Some(1)));
    assert!(executor_events
        .iter()
        .any(|e| e.kind == LogKind::GenericOutput
            && e.payload["text"]
                .as_str()
                .unwrap()
                .contains("impl attempt 5")));

    // CLI role and round filters compose with JSON and follow mode.
    let advisor_round2_json = factory(
        &case.root,
        &["logs", &task.id, "--role", "advisor", "--round", "2", "--json"],
    );
    assert!(
        advisor_round2_json.status.success(),
        "{}",
        String::from_utf8_lossy(&advisor_round2_json.stderr)
    );
    let filtered: Vec<LogEvent> =
        serde_json::from_slice(&advisor_round2_json.stdout).unwrap();
    assert!(!filtered.is_empty());
    assert!(filtered.iter().all(|e| {
        e.role == Some(LogRole::Advisor) && e.round == Some(2) && e.attempt == Some(3)
    }));
    let seqs: Vec<i64> = filtered.iter().map(|e| e.seq).collect();
    assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]), "{seqs:?}");
    let follow = factory(
        &case.root,
        &["logs", &task.id, "--role", "advisor", "--round", "2", "--follow", "--json"],
    );
    assert!(follow.status.success(), "{}", String::from_utf8_lossy(&follow.stderr));
    let followed: Vec<LogEvent> = String::from_utf8_lossy(&follow.stdout)
        .lines()
        .map(|line| serde_json::from_str::<LogEvent>(line).unwrap())
        .collect();
    assert_eq!(
        followed.iter().map(|e| e.seq).collect::<Vec<_>>(),
        filtered.iter().map(|e| e.seq).collect::<Vec<_>>()
    );
    let executor_json = factory(
        &case.root,
        &["logs", &task.id, "--role", "executor", "--attempt", "4", "--json"],
    );
    assert!(executor_json.status.success());
    let executor_filtered: Vec<LogEvent> =
        serde_json::from_slice(&executor_json.stdout).unwrap();
    assert!(executor_filtered.iter().all(|e| {
        e.role == Some(LogRole::Executor) && e.attempt == Some(4)
    }));
    assert!(executor_filtered
        .iter()
        .any(|e| e.kind == LogKind::ValidationFinished && e.payload["verdict"] == "FAIL"));
    let unknown_role = factory(&case.root, &["logs", &task.id, "--role", "nobody"]);
    assert_eq!(unknown_role.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&unknown_role.stderr).contains("expected executor or advisor"));
    let advisory_only = factory(
        &case.root,
        &["logs", &task.id, "--only", "advisory", "--json"],
    );
    assert!(advisory_only.status.success());
    let advisory_kinds: Vec<LogEvent> = serde_json::from_slice(&advisory_only.stdout).unwrap();
    assert!(!advisory_kinds.is_empty());
    assert!(advisory_kinds
        .iter()
        .all(|e| LogKind::advisory_kinds().contains(&e.kind)));
    let human = factory(
        &case.root,
        &["logs", &task.id, "--role", "advisor", "--round", "2"],
    );
    let human_text = String::from_utf8_lossy(&human.stdout);
    assert!(human_text.contains("role=advisor"), "{human_text}");
    assert!(human_text.contains("run=1"), "{human_text}");
    assert!(human_text.contains("round=2"), "{human_text}");
}
