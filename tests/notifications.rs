use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use factory::executor::CommandExecutor;
use factory::git::Git;
use factory::notifications::{
    run_test_notification_with_config, run_test_notification_with_config_and_env, Dispatcher,
    HttpTelegramSender, TelegramError, TelegramSender, TELEGRAM_SECRET_NAME,
    TELEGRAM_TOKEN_ENV_NAME, TEST_MESSAGE,
};
use factory::orchestrator::Orchestrator;
use factory::secrets::{CredentialStore, MachineConfig, SecretError};
use factory::storage::{
    AdvisorReviewCompletion, FinalizationOutcome, NewAdvisorDecision, NewAdvisorFinding,
    NewAdvisorReviewStart, NewTask, Store, TaskEvidence,
};
use factory::task::{Stage, TaskState};
use factory::worker::Worker;

fn write_config(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("config.toml");
    std::fs::write(&path, body).unwrap();
    path
}

fn write_secret_file(dir: &Path, name: &str, content: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, content).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o600);
        std::fs::set_permissions(&path, perms).unwrap();
    }
    path
}

async fn open_store(dir: &Path, config_path: &Path) -> Store {
    let store = Store::open(&dir.join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(config_path)
        .with_credentials(Arc::new(FakeCreds::with_token("synthetic-test-token")));
    store
}

async fn seed_task(store: &Store, project_id: &str, task_id: &str) {
    let repo_path = format!("/tmp/repo-{project_id}");
    store
        .register_project(project_id, &repo_path, "alpha-project", "main")
        .await
        .unwrap();
    store
        .insert_task(&NewTask {
            id: task_id.to_string(),
            project_id: project_id.to_string(),
            title: "Add Telegram integration".to_string(),
            specification: "# Add Telegram integration\n".to_string(),
        })
        .await
        .unwrap();
}

#[derive(Default)]
struct FakeCreds {
    values: Mutex<HashMap<String, String>>,
    requested: Mutex<Vec<String>>,
}

impl FakeCreds {
    fn with_token(token: &str) -> Self {
        let creds = Self::default();
        creds
            .values
            .lock()
            .unwrap()
            .insert(TELEGRAM_SECRET_NAME.to_string(), token.to_string());
        creds
    }

    fn requested(&self) -> Vec<String> {
        self.requested.lock().unwrap().clone()
    }
}

impl CredentialStore for FakeCreds {
    fn set(&self, name: &str, value: &str) -> Result<(), SecretError> {
        self.values
            .lock()
            .unwrap()
            .insert(name.to_string(), value.to_string());
        Ok(())
    }

    fn get(&self, name: &str) -> Result<Option<String>, SecretError> {
        self.requested.lock().unwrap().push(name.to_string());
        Ok(self.values.lock().unwrap().get(name).cloned())
    }

    fn delete(&self, name: &str) -> Result<bool, SecretError> {
        Ok(self.values.lock().unwrap().remove(name).is_some())
    }
}

struct FakeSender {
    responses: Mutex<VecDeque<Result<(), TelegramError>>>,
    calls: Mutex<Vec<(String, String, String)>>,
}

impl FakeSender {
    fn always_ok() -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn with_responses(responses: Vec<Result<(), TelegramError>>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses.into()),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> Vec<(String, String, String)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl TelegramSender for FakeSender {
    async fn send_message(
        &self,
        token: &str,
        chat_id: &str,
        text: &str,
    ) -> Result<(), TelegramError> {
        self.calls
            .lock()
            .unwrap()
            .push((token.to_string(), chat_id.to_string(), text.to_string()));
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(()))
    }
}

#[tokio::test]
async fn worker_uses_injected_dispatcher_for_retry_and_delivery() {
    exercise_worker_with_injected_dependencies().await;
}

#[tokio::test]
async fn worker_hostile_host_and_telegram_environment_child() {
    if std::env::var_os("FACTORY_HOSTILE_WORKER_CHILD").is_none() {
        return;
    }
    exercise_worker_with_injected_dependencies().await;
    println!("hostile worker environment isolation verified");
}

#[test]
fn worker_ignores_conflicting_host_and_inherited_telegram_environment() {
    let tmp = tempfile::tempdir().unwrap();
    let host_home = tmp.path().join("hostile-host");
    std::fs::create_dir_all(&host_home).unwrap();
    std::fs::write(
        host_home.join("config.toml"),
        "[secrets]\nbackend = \"env\"\ninject = [\"HOSTILE_API_KEY\"]\n\n[notifications.telegram]\nenabled = true\nchat_id = \"hostile-chat\"\n",
    )
    .unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "worker_hostile_host_and_telegram_environment_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("FACTORY_HOSTILE_WORKER_CHILD", "1")
        .env("FACTORY_HOME", host_home)
        .env(TELEGRAM_TOKEN_ENV_NAME, "inherited-telegram-token")
        .env("FACTORY_TELEGRAM_API_BASE", "http://127.0.0.1:9")
        .env("TELEGRAM_API_BASE", "http://127.0.0.1:9")
        .env("FACTORY_TELEGRAM_API_URL", "http://127.0.0.1:9")
        .env("TELEGRAM_API_URL", "http://127.0.0.1:9")
        .env_remove("FACTORY_REQUIRE_LINUX_INTEGRATIONS")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "hostile host/telegram child failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains("hostile worker environment isolation verified"),
        "child did not complete the hostile environment scenario:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}


async fn exercise_worker_with_injected_dependencies() {
    let tmp = tempfile::tempdir().unwrap();
    let store_cfg = write_config(
        tmp.path(),
        "[notifications.telegram]\nenabled = true\nchat_id = \"store-enabled\"\n",
    );
    let dispatcher_cfg = tmp.path().join("dispatcher.toml");
    std::fs::write(
        &dispatcher_cfg,
        "[notifications.telegram]\nenabled = true\nchat_id = \"123\"\n",
    )
    .unwrap();
    let store = open_store(tmp.path(), &store_cfg).await;
    seed_task(&store, "alpha", "TASK-WORKER").await;
    store.pause_task("TASK-WORKER", None).await.unwrap();
    std::fs::write(
        &store_cfg,
        "[notifications.telegram]\nenabled = false\nchat_id = \"store-disabled\"\n",
    )
    .unwrap();

    let creds = Arc::new(FakeCreds::with_token("synthetic-worker-token"));
    let sender = FakeSender::with_responses(vec![
        Err(TelegramError {
            retry_after_secs: Some(7),
            message: "synthetic retry".to_string(),
        }),
        Ok(()),
    ]);
    let dispatcher = Dispatcher::with_dependencies(store.clone(), creds.clone(), sender.clone())
        .with_config_path(&dispatcher_cfg)
        .with_poll_interval(Duration::from_millis(20))
        .with_backoff_base(Duration::from_millis(20));
    let executor = CommandExecutor::with_machine_config(
        creds.clone(),
        tmp.path().join("absent-executor.toml"),
    )
    .with_task_logs_dir(tmp.path().join("task-logs"));
    let orchestrator = Orchestrator::new(store.clone(), Git::new(), Arc::new(executor));
    let mut worker = Worker::new(orchestrator).with_notification_dispatcher(dispatcher);
    worker.poll_interval = Duration::from_millis(20);
    let (shutdown_tx, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let worker_task = tokio::spawn(async move { worker.run(shutdown_rx).await });

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let rows = store.list_notifications().await.unwrap();
        if rows.iter().any(|row| {
            row.task_id == "TASK-WORKER" && row.status == "pending" && row.attempts == 1
        }) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "worker did not record the injected retry: {rows:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(sender.calls().len(), 1);
    assert_eq!(sender.calls()[0].0, "synthetic-worker-token");
    assert_eq!(sender.calls()[0].1, "123");
    assert_eq!(creds.requested(), vec![TELEGRAM_SECRET_NAME.to_string()]);

    sqlx::query("UPDATE notifications SET next_attempt_at = ?")
        .bind("2000-01-01T00:00:00.000Z")
        .execute(store.pool())
        .await
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let rows = store.list_notifications().await.unwrap();
        if rows.iter().any(|row| {
            row.task_id == "TASK-WORKER" && row.status == "delivered" && row.attempts == 2
        }) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "worker did not record injected delivery: {rows:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(sender.calls().len(), 2);
    assert_eq!(
        creds.requested(),
        vec![TELEGRAM_SECRET_NAME.to_string(), TELEGRAM_SECRET_NAME.to_string()]
    );

    let task = store.get_task("TASK-WORKER").await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Paused);
    shutdown_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), worker_task)
        .await
        .expect("worker did not stop after shutdown")
        .unwrap()
        .unwrap();
    assert_eq!(sender.calls().len(), 2);
}

#[tokio::test]
async fn lifecycle_events_are_enqueued_in_the_task_transaction_with_content() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = write_config(
        tmp.path(),
        "[notifications.telegram]\nenabled = true\nchat_id = \"123456789\"\n",
    );
    let store = open_store(tmp.path(), &cfg).await;

    seed_task(&store, "alpha", "TASK-001").await;
    let claimed = store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(claimed.id, "TASK-001");
    let rows = store.list_notifications().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].event, "running");
    assert_eq!(rows[0].status, "pending");
    assert_eq!(rows[0].attempts, 0);
    assert!(rows[0].message.contains("alpha-project"));
    assert!(rows[0].message.contains("TASK-001"));
    assert!(rows[0].message.contains("Add Telegram integration"));
    assert!(rows[0].message.contains("running"));

    // validating is not in the default event list.
    store.set_validating("TASK-001").await.unwrap();
    assert_eq!(store.list_notifications().await.unwrap().len(), 1);

    let evidence = TaskEvidence {
        branch: Some("factory/TASK-001-add-telegram-integration".to_string()),
        commit: Some("a3f82bc".to_string()),
        workspace_path: Some("/tmp/work".to_string()),
        validation_json: None,
        executor_output_tail: Some("RAW-EXECUTOR-LOG-SECRET".to_string()),
    };
    store
        .finish(
            "TASK-001",
            TaskState::Completed,
            Some("completed; validation passed"),
            None,
            Some(&evidence),
        )
        .await
        .unwrap();
    let rows = store.list_notifications().await.unwrap();
    assert_eq!(rows.len(), 2);
    let completed = &rows[1];
    assert_eq!(completed.event, "completed");
    assert!(completed.message.contains("Task completed"));
    assert!(completed
        .message
        .contains("Branch: factory/TASK-001-add-telegram-integration"));
    assert!(completed.message.contains("Duration:"));
    assert!(completed.message.contains("Commit: a3f82bc"));
    assert!(!completed.message.contains("RAW-EXECUTOR-LOG-SECRET"));

    // Validation failure includes stage and concise reason, never raw logs.
    seed_task(&store, "beta", "TASK-002").await;
    store.claim_next_task().await.unwrap().unwrap();
    store.set_validating("TASK-002").await.unwrap();
    let failure_evidence = TaskEvidence {
        branch: Some("factory/TASK-002-add-telegram-integration".to_string()),
        commit: None,
        workspace_path: Some("/tmp/work2".to_string()),
        validation_json: None,
        executor_output_tail: Some("ANOTHER-RAW-LOG".to_string()),
    };
    store
        .finish(
            "TASK-002",
            TaskState::Failed,
            Some("failed"),
            Some((Stage::Validation, "validation failed: 'cargo test' (exit Some(1))")),
            Some(&failure_evidence),
        )
        .await
        .unwrap();
    let rows = store.list_notifications().await.unwrap();
    let failed = rows.iter().find(|r| r.task_id == "TASK-002" && r.event == "failed").unwrap();
    assert!(failed.message.contains("Task failed"));
    assert!(failed.message.contains("Stage: validation"));
    assert!(failed.message.contains("Reason: validation failed: 'cargo test' (exit Some(1))"));
    assert!(!failed.message.contains("ANOTHER-RAW-LOG"));

    // Interrupted task produces the interrupted event.
    seed_task(&store, "gamma", "TASK-003").await;
    store.claim_next_task().await.unwrap().unwrap();
    let interrupted = store.reconcile_interrupted().await.unwrap();
    assert_eq!(interrupted.len(), 1);
    let rows = store.list_notifications().await.unwrap();
    let interrupted_row = rows
        .iter()
        .find(|r| r.task_id == "TASK-003" && r.event == "interrupted")
        .unwrap();
    assert!(interrupted_row.message.contains("interrupted"));
    assert!(interrupted_row.message.contains("Stage: execution"));
}

#[tokio::test]
async fn event_filter_restricts_outbox_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = write_config(
        tmp.path(),
        "[notifications.telegram]\nenabled = true\nchat_id = \"42\"\nevents = [\"failed\"]\n",
    );
    let store = open_store(tmp.path(), &cfg).await;

    seed_task(&store, "alpha", "TASK-001").await;
    store.claim_next_task().await.unwrap().unwrap();
    store.set_validating("TASK-001").await.unwrap();
    store
        .finish("TASK-001", TaskState::Completed, Some("completed"), None, None)
        .await
        .unwrap();
    assert!(store.list_notifications().await.unwrap().is_empty());

    seed_task(&store, "alpha", "TASK-002").await;
    store.claim_next_task().await.unwrap().unwrap();
    store
        .finish(
            "TASK-002",
            TaskState::Failed,
            Some("failed"),
            Some((Stage::Validation, "boom")),
            None,
        )
        .await
        .unwrap();
    let rows = store.list_notifications().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].event, "failed");
    assert_eq!(rows[0].task_id, "TASK-002");
}

#[tokio::test]
async fn disabled_or_missing_config_creates_no_outbox_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = write_config(
        tmp.path(),
        "[notifications.telegram]\nenabled = false\nchat_id = \"42\"\n",
    );
    let store = open_store(tmp.path(), &cfg).await;
    seed_task(&store, "alpha", "TASK-001").await;
    store.claim_next_task().await.unwrap().unwrap();
    store
        .finish("TASK-001", TaskState::Completed, Some("completed"), None, None)
        .await
        .unwrap();
    assert!(store.list_notifications().await.unwrap().is_empty());

    let missing_cfg = tmp.path().join("does-not-exist.toml");
    let store = open_store(tmp.path(), &missing_cfg).await;
    seed_task(&store, "alpha", "TASK-002").await;
    store.claim_next_task().await.unwrap().unwrap();
    assert!(store.list_notifications().await.unwrap().is_empty());
}

#[tokio::test]
async fn notification_insert_failure_rolls_back_task_transition() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = write_config(
        tmp.path(),
        "[notifications.telegram]\nenabled = true\nchat_id = \"42\"\n",
    );
    let store = open_store(tmp.path(), &cfg).await;
    seed_task(&store, "alpha", "TASK-001").await;
    sqlx::query("DROP TABLE notifications")
        .execute(store.pool())
        .await
        .unwrap();

    let err = store
        .transition("TASK-001", TaskState::Queued, TaskState::Running, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("notifications"), "{err}");
    let task = store.get_task("TASK-001").await.unwrap().unwrap();
    assert_eq!(task.state, TaskState::Queued);
    let events = store.task_events("TASK-001").await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "submitted");
}

#[tokio::test]
async fn dispatcher_respects_rate_limit_and_does_not_resend_delivered() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = write_config(
        tmp.path(),
        "[notifications.telegram]\nenabled = true\nchat_id = \"123\"\n",
    );
    let store = open_store(tmp.path(), &cfg).await;
    seed_task(&store, "alpha", "TASK-001").await;
    store.claim_next_task().await.unwrap().unwrap();

    let sender = FakeSender::with_responses(vec![
        Err(TelegramError {
            retry_after_secs: Some(7),
            message: "Telegram API error 429: Too Many Requests".to_string(),
        }),
        Ok(()),
    ]);
    let mut dispatcher = Dispatcher::with_dependencies(
        store.clone(),
        Arc::new(FakeCreds::with_token("bot-token")),
        sender.clone(),
    )
    .with_config_path(&cfg)
    .with_backoff_base(Duration::from_millis(100));

    dispatcher.tick().await.unwrap();
    assert_eq!(sender.calls().len(), 1);
    let rows = store.list_notifications().await.unwrap();
    assert_eq!(rows[0].status, "pending");
    assert_eq!(rows[0].attempts, 1);
    let next = chrono::DateTime::parse_from_rfc3339(rows[0].next_attempt_at.as_deref().unwrap())
        .unwrap()
        .with_timezone(&chrono::Utc);
    let delta = (next - chrono::Utc::now()).num_milliseconds();
    assert!(delta > 5_000, "rate limit interval not respected: {delta}ms");

    // Not due yet: another tick must not call Telegram.
    dispatcher.tick().await.unwrap();
    assert_eq!(sender.calls().len(), 1);

    sqlx::query("UPDATE notifications SET next_attempt_at = ?")
        .bind("2000-01-01T00:00:00.000Z")
        .execute(store.pool())
        .await
        .unwrap();
    dispatcher.tick().await.unwrap();
    assert_eq!(sender.calls().len(), 2);
    let rows = store.list_notifications().await.unwrap();
    assert_eq!(rows[0].status, "delivered");
    assert_eq!(rows[0].attempts, 2);
    assert!(rows[0].delivered_at.is_some());
    assert!(sender.calls()[0].2.contains("alpha-project"));

    // Restart: a new dispatcher must not resend the delivered notification,
    // but must deliver a notification still pending.
    seed_task(&store, "beta", "TASK-002").await;
    store.claim_next_task().await.unwrap().unwrap();
    let sender2 = FakeSender::always_ok();
    let mut restarted = Dispatcher::with_dependencies(
        store.clone(),
        Arc::new(FakeCreds::with_token("bot-token")),
        sender2.clone(),
    )
    .with_config_path(&cfg);
    restarted.tick().await.unwrap();
    let calls = sender2.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].2.contains("TASK-002"));
    let rows = store.list_notifications().await.unwrap();
    assert_eq!(rows.iter().filter(|r| r.status == "delivered").count(), 2);
}

#[tokio::test]
async fn dispatcher_uses_exponential_backoff_and_stops_after_five_attempts() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = write_config(
        tmp.path(),
        "[notifications.telegram]\nenabled = true\nchat_id = \"123\"\n",
    );
    let store = open_store(tmp.path(), &cfg).await;
    seed_task(&store, "alpha", "TASK-001").await;
    store.claim_next_task().await.unwrap().unwrap();

    let sender = FakeSender::with_responses(
        (0..10)
            .map(|_| {
                Err(TelegramError {
                    retry_after_secs: None,
                    message: "network unavailable".to_string(),
                })
            })
            .collect(),
    );
    let mut dispatcher = Dispatcher::with_dependencies(
        store.clone(),
        Arc::new(FakeCreds::with_token("bot-token")),
        sender.clone(),
    )
    .with_config_path(&cfg)
    .with_backoff_base(Duration::from_millis(200));

    let mut previous_delay = 0i64;
    for attempt in 1..=4 {
        dispatcher.tick().await.unwrap();
        assert_eq!(sender.calls().len(), attempt as usize);
        let rows = store.list_notifications().await.unwrap();
        assert_eq!(rows[0].status, "pending");
        assert_eq!(rows[0].attempts, attempt);
        let next =
            chrono::DateTime::parse_from_rfc3339(rows[0].next_attempt_at.as_deref().unwrap())
                .unwrap()
                .with_timezone(&chrono::Utc);
        let delay = (next - chrono::Utc::now()).num_milliseconds();
        assert!(
            delay > previous_delay,
            "attempt {attempt}: delay {delay}ms did not exceed previous {previous_delay}ms"
        );
        previous_delay = delay;
        sqlx::query("UPDATE notifications SET next_attempt_at = ?")
            .bind("2000-01-01T00:00:00.000Z")
            .execute(store.pool())
            .await
            .unwrap();
    }

    dispatcher.tick().await.unwrap();
    assert_eq!(sender.calls().len(), 5);
    let rows = store.list_notifications().await.unwrap();
    assert_eq!(rows[0].status, "failed");
    assert_eq!(rows[0].attempts, 5);
    assert!(rows[0].next_attempt_at.is_none());

    // No further attempts after the limit, even when forced due.
    sqlx::query("UPDATE notifications SET next_attempt_at = ?")
        .bind("2000-01-01T00:00:00.000Z")
        .execute(store.pool())
        .await
        .unwrap();
    dispatcher.tick().await.unwrap();
    assert_eq!(sender.calls().len(), 5);
}

#[tokio::test]
async fn missing_credentials_or_chat_skip_delivery_without_losing_pending() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = write_config(
        tmp.path(),
        "[notifications.telegram]\nenabled = true\nchat_id = \"123\"\n",
    );
    let store = open_store(tmp.path(), &cfg).await;
    seed_task(&store, "alpha", "TASK-001").await;
    store.claim_next_task().await.unwrap().unwrap();

    let sender = FakeSender::always_ok();
    let mut no_token = Dispatcher::with_dependencies(
        store.clone(),
        Arc::new(FakeCreds::default()),
        sender.clone(),
    )
    .with_config_path(&cfg);
    no_token.tick().await.unwrap();
    assert!(sender.calls().is_empty());
    let rows = store.list_notifications().await.unwrap();
    assert_eq!(rows[0].status, "pending");
    assert_eq!(rows[0].attempts, 0);

    let no_chat_cfg = write_config(
        tmp.path(),
        "[notifications.telegram]\nenabled = true\n",
    );
    let mut no_chat = Dispatcher::with_dependencies(
        store.clone(),
        Arc::new(FakeCreds::with_token("bot-token")),
        sender.clone(),
    )
    .with_config_path(&no_chat_cfg);
    no_chat.tick().await.unwrap();
    assert!(sender.calls().is_empty());
    let rows = store.list_notifications().await.unwrap();
    assert_eq!(rows[0].status, "pending");
    assert_eq!(rows[0].attempts, 0);
}

#[tokio::test]
async fn test_notification_reports_success_and_failure_without_token() {
    let tmp = tempfile::tempdir().unwrap();
    let config_path = write_config(
        tmp.path(),
        "[notifications.telegram]\nenabled = true\nchat_id = \"42\"\n",
    );
    let config = MachineConfig::load_from(&config_path).unwrap();
    let creds = FakeCreds::with_token("123:super-secret-token");

    let sender = FakeSender::always_ok();
    let chat = run_test_notification_with_config(&config, &creds, sender.as_ref())
        .await
        .unwrap();
    assert_eq!(chat, "42");
    let calls = sender.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "123:super-secret-token");
    assert_eq!(calls[0].1, "42");
    assert_eq!(calls[0].2, TEST_MESSAGE);

    let failing = FakeSender::with_responses(vec![Err(TelegramError {
        retry_after_secs: None,
        message: "request failed for https://api.telegram.org/bot123:super-secret-token/sendMessage"
            .to_string(),
    })]);
    let err = run_test_notification_with_config(&config, &creds, failing.as_ref())
        .await
        .unwrap_err();
    let message = err.to_string();
    assert!(message.contains("failed"));
    assert!(!message.contains("super-secret-token"));

    let no_token_config = MachineConfig::load_from(
        &write_config(tmp.path(), "[notifications.telegram]\nenabled = true\nchat_id = \"42\"\n"),
    )
    .unwrap();
    let err = run_test_notification_with_config(
        &no_token_config,
        &FakeCreds::default(),
        FakeSender::always_ok().as_ref(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains(TELEGRAM_SECRET_NAME));
    assert!(!err.to_string().contains("super-secret-token"));

    let disabled_path = write_config(
        tmp.path(),
        "[notifications.telegram]\nenabled = false\nchat_id = \"42\"\n",
    );
    let disabled = MachineConfig::load_from(&disabled_path).unwrap();
    let never_called = FakeSender::always_ok();
    let err = run_test_notification_with_config(&disabled, &creds, never_called.as_ref())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("disabled"));
    assert!(never_called.calls().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn env_backend_resolves_telegram_token_for_test_and_dispatcher_without_native_access() {
    let tmp = tempfile::tempdir().unwrap();
    let env_dir = tmp.path().join("env-backend");
    std::fs::create_dir_all(&env_dir).unwrap();
    let secret_file = write_secret_file(
        &env_dir,
        "secrets.env",
        "TELEGRAM_BOT_TOKEN=file-token\nAPI_KEY=unrelated-value\n",
    );
    let cfg = write_config(
        &env_dir,
        &format!(
            "[secrets]\nbackend = \"env\"\nenv_file = {:?}\n\n[notifications.telegram]\nenabled = true\nchat_id = \"42\"\n",
            secret_file.display().to_string()
        ),
    );
    let config = MachineConfig::load_from(&cfg).unwrap();
    let creds = FakeCreds::with_token("native-token-should-not-be-used");
    let sender = FakeSender::always_ok();
    let chat = run_test_notification_with_config_and_env(
        &config,
        &creds,
        sender.as_ref(),
        &|name| (name == TELEGRAM_TOKEN_ENV_NAME).then(|| "process-token".to_string()),
    )
    .await
    .unwrap();
    assert_eq!(chat, "42");
    assert_eq!(sender.calls()[0].0, "process-token");
    assert!(creds.requested().is_empty());

    let file_sender = FakeSender::always_ok();
    run_test_notification_with_config_and_env(
        &config,
        &creds,
        file_sender.as_ref(),
        &|_: &str| -> Option<String> { None },
    )
    .await
    .unwrap();
    assert_eq!(file_sender.calls()[0].0, "file-token");
    assert!(creds.requested().is_empty());

    let missing_dir = tmp.path().join("missing-token");
    std::fs::create_dir_all(&missing_dir).unwrap();
    let missing_file = write_secret_file(
        &missing_dir,
        "secrets.env",
        "API_KEY=unrelated-value\n",
    );
    let missing_cfg_path = write_config(
        &missing_dir,
        &format!(
            "[secrets]\nbackend = \"env\"\nenv_file = {:?}\n\n[notifications.telegram]\nenabled = true\nchat_id = \"42\"\n",
            missing_file.display().to_string()
        ),
    );
    let missing_config = MachineConfig::load_from(&missing_cfg_path).unwrap();
    let err = run_test_notification_with_config_and_env(
        &missing_config,
        &creds,
        FakeSender::always_ok().as_ref(),
        &|_: &str| -> Option<String> { None },
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains(TELEGRAM_TOKEN_ENV_NAME), "{err}");
    assert!(err.contains("telegram"), "{err}");
    assert!(!err.contains("unrelated-value"), "{err}");
    assert!(!err.contains("native-token-should-not-be-used"), "{err}");
    assert!(creds.requested().is_empty());

    // Dispatcher background delivery reads the file token in env mode.
    let store = open_store(tmp.path(), &cfg).await;
    seed_task(&store, "alpha", "TASK-001").await;
    store.claim_next_task().await.unwrap().unwrap();
    let dispatch_sender = FakeSender::always_ok();
    let mut dispatcher = Dispatcher::with_dependencies(
        store.clone(),
        Arc::new(FakeCreds::default()),
        dispatch_sender.clone(),
    )
    .with_config_path(&cfg)
    .with_env_provider(Arc::new(|_: &str| -> Option<String> { None }));
    dispatcher.tick().await.unwrap();
    assert_eq!(dispatch_sender.calls().len(), 1);
    assert_eq!(dispatch_sender.calls()[0].0, "file-token");
    assert_eq!(dispatch_sender.calls()[0].1, "42");

    // Missing env token skips delivery without losing the pending row.
    seed_task(&store, "beta", "TASK-002").await;
    store.claim_next_task().await.unwrap().unwrap();
    let missing_sender = FakeSender::always_ok();
    let mut missing_dispatch = Dispatcher::with_dependencies(
        store.clone(),
        Arc::new(FakeCreds::default()),
        missing_sender.clone(),
    )
    .with_config_path(&missing_cfg_path)
    .with_env_provider(Arc::new(|_: &str| -> Option<String> { None }));
    missing_dispatch.tick().await.unwrap();
    assert!(missing_sender.calls().is_empty());
    let rows = store.list_notifications().await.unwrap();
    assert!(
        rows.iter()
            .any(|row| row.task_id == "TASK-002" && row.status == "pending"),
        "{rows:?}"
    );
}

fn read_http_request(stream: &mut std::net::TcpStream) -> String {
    use std::io::Read;
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = stream.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&data);
        if let Some(idx) = text.find("\r\n\r\n") {
            let headers = &text[..idx];
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower
                        .strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            if data.len() >= idx + 4 + content_length {
                break;
            }
        }
    }
    String::from_utf8_lossy(&data).to_string()
}

fn mock_telegram(
    status: &'static str,
    body: &'static str,
) -> (String, std::thread::JoinHandle<String>) {
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = read_http_request(&mut stream);
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).unwrap();
        request
    });
    (format!("http://{addr}"), handle)
}

fn advisor_finding(
    key: &str,
    statement: &str,
    location: Option<&str>,
    discovered_round: u32,
) -> NewAdvisorFinding {
    NewAdvisorFinding {
        finding_key: key.to_string(),
        origin: "discovery".to_string(),
        basis: Some("requirement".to_string()),
        statement: statement.to_string(),
        requirement: "Requirement R1".to_string(),
        evidence: "missing guard".to_string(),
        location: location.map(str::to_string),
        consequence: "unsafe input is accepted".to_string(),
        expected: "reject empty input".to_string(),
        causal_evidence: None,
        discovered_round,
        discovered_attempt: 1,
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_and_complete_review(
    store: &Store,
    task_id: &str,
    generation: i64,
    run_number: u32,
    max_rounds: u32,
    strict: bool,
    round_number: u32,
    attempt_number: u32,
    verdict: &str,
    run_status: &str,
    exhaustion_cause: Option<&str>,
    findings: Vec<NewAdvisorFinding>,
    decisions: Vec<NewAdvisorDecision>,
) -> (i64, i64) {
    let run = store
        .get_or_create_advisor_run(
            task_id,
            run_number,
            "IN_PROGRESS",
            Some("review"),
            "{}",
            max_rounds,
            strict,
            "spec",
        )
        .await
        .unwrap();
    let review_id = store
        .start_advisor_review(
            generation,
            task_id,
            &NewAdvisorReviewStart {
                run_id: run.id,
                round_number,
                mode: if round_number == 1 {
                    "discovery".to_string()
                } else {
                    "verification".to_string()
                },
                attempt_number,
                started_at: "2026-01-01T00:00:00Z".to_string(),
                candidate_identity: format!("candidate-{round_number}"),
                spec_identity: "spec".to_string(),
                validation_json: None,
                context_json: None,
                repair_context_json: None,
            },
        )
        .await
        .unwrap()
        .unwrap();
    let completed = store
        .complete_advisor_review(
            generation,
            task_id,
            &AdvisorReviewCompletion {
                run_id: run.id,
                review_id,
                verdict: verdict.to_string(),
                finished_at: "2026-01-01T00:01:00Z".to_string(),
                response_json: None,
                findings,
                decisions,
                resolved_finding_keys: Vec::new(),
                run_status: run_status.to_string(),
                exhaustion_cause: exhaustion_cause.map(str::to_string),
                run_finished_at: Some("2026-01-01T00:01:00Z".to_string()),
            },
        )
        .await
        .unwrap();
    assert!(completed, "review completion should commit");
    (run.id, review_id)
}

async fn record_failed_advisor_review(
    store: &Store,
    task_id: &str,
    generation: i64,
    run_number: u32,
    max_rounds: u32,
    strict: bool,
    kind: &str,
    detail: &str,
) {
    let run = store
        .get_or_create_advisor_run(
            task_id,
            run_number,
            "IN_PROGRESS",
            Some("review"),
            "{}",
            max_rounds,
            strict,
            "spec",
        )
        .await
        .unwrap();
    let review_id = store
        .start_advisor_review(
            generation,
            task_id,
            &NewAdvisorReviewStart {
                run_id: run.id,
                round_number: 1,
                mode: "discovery".to_string(),
                attempt_number: 1,
                started_at: "2026-01-01T00:00:00Z".to_string(),
                candidate_identity: "candidate-1".to_string(),
                spec_identity: "spec".to_string(),
                validation_json: None,
                context_json: None,
                repair_context_json: None,
            },
        )
        .await
        .unwrap()
        .unwrap();
    let recorded = store
        .record_advisor_review_error(
            generation,
            task_id,
            run.id,
            review_id,
            "2026-01-01T00:01:00Z",
            kind,
            detail,
            None,
        )
        .await
        .unwrap();
    assert!(recorded, "advisor error should be recorded");
}

#[tokio::test]
async fn advisor_terminal_notifications_enrich_existing_events_and_distinguish_outcomes() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = write_config(
        tmp.path(),
        "[notifications.telegram]\nenabled = true\nchat_id = \"42\"\nevents = [\"completed\", \"failed\"]\n",
    );
    let store = open_store(tmp.path(), &cfg).await;

    // APPROVED: existing completed notification is enriched.
    seed_task(&store, "alpha", "TASK-APPROVED").await;
    let task = store.claim_next_task().await.unwrap().unwrap();
    start_and_complete_review(
        &store,
        &task.id,
        task.claim_generation,
        1,
        2,
        false,
        1,
        1,
        "approve",
        "APPROVED",
        None,
        Vec::new(),
        Vec::new(),
    )
    .await;
    let evidence = TaskEvidence {
        branch: Some("factory/TASK-APPROVED".to_string()),
        commit: Some("abc1234".to_string()),
        workspace_path: None,
        validation_json: None,
        executor_output_tail: Some("RAW-AGENT-OUTPUT".to_string()),
    };
    assert_eq!(
        store
            .finish_owned(
                &task.id,
                task.claim_generation,
                TaskState::Completed,
                Some("SUCCEEDED"),
                None,
                Some(&evidence),
            )
            .await
            .unwrap(),
        FinalizationOutcome::Committed
    );
    let rows = store.list_notifications().await.unwrap();
    assert_eq!(rows.len(), 1);
    let approved = &rows[0];
    assert_eq!(approved.event, "completed");
    assert!(approved.message.contains("Advisor status: APPROVED"));
    assert!(approved.message.contains("Reviewer: review"));
    assert!(approved.message.contains("Rounds: 1/2"));
    assert!(approved
        .message
        .contains("Blockers: 0 resolved, 0 remaining (0 total)"));
    assert!(approved.message.contains("Task outcome: SUCCEEDED"));
    assert!(approved.message.contains("Commit: abc1234"));
    assert!(approved.message.contains("factory show TASK-APPROVED"));
    assert!(!approved.message.contains("RAW-AGENT-OUTPUT"));
    assert!(!approved.message.contains("advisory_approved"));

    // Non-strict EXHAUSTED: completed notification reports warnings.
    seed_task(&store, "alpha", "TASK-WARN").await;
    let task = store.claim_next_task().await.unwrap().unwrap();
    start_and_complete_review(
        &store,
        &task.id,
        task.claim_generation,
        1,
        3,
        false,
        1,
        1,
        "blockers",
        "EXHAUSTED",
        Some("round_budget"),
        vec![advisor_finding(
            "F1",
            "Missing retry bound for unicode messages",
            Some("src/notifications.rs:120"),
            1,
        )],
        Vec::new(),
    )
    .await;
    let warn_evidence = TaskEvidence {
        branch: Some("factory/TASK-WARN".to_string()),
        commit: Some("def5678".to_string()),
        workspace_path: None,
        validation_json: None,
        executor_output_tail: None,
    };
    store
        .finish_owned(
            &task.id,
            task.claim_generation,
            TaskState::Completed,
            Some("SUCCEEDED"),
            None,
            Some(&warn_evidence),
        )
        .await
        .unwrap();
    let rows = store.list_notifications().await.unwrap();
    let warn = rows
        .iter()
        .find(|row| row.task_id == "TASK-WARN" && row.event == "completed")
        .unwrap();
    assert!(warn.message.contains("Advisor status: EXHAUSTED"));
    assert!(warn.message.contains("Rounds: 1/3"));
    assert!(warn.message.contains("Exhaustion cause: round_budget"));
    assert!(warn.message.contains("round budget exhausted"));
    assert!(warn.message.contains("F1"));
    assert!(warn.message.contains("src/notifications.rs:120"));
    assert!(warn
        .message
        .contains("Missing retry bound for unicode messages"));
    assert!(warn.message.contains("Task outcome: SUCCEEDED"));
    assert!(warn.message.contains("HCF committed with warnings"));
    assert!(!warn.message.contains("advisory_exhausted"));

    // Strict EXHAUSTED: failed notification explains stopped for review.
    seed_task(&store, "alpha", "TASK-STRICT").await;
    let task = store.claim_next_task().await.unwrap().unwrap();
    start_and_complete_review(
        &store,
        &task.id,
        task.claim_generation,
        1,
        1,
        true,
        1,
        1,
        "blockers",
        "EXHAUSTED",
        Some("attempt_budget"),
        vec![advisor_finding("F1", "Guard is bypassed", Some("src/lib.rs:42"), 1)],
        Vec::new(),
    )
    .await;
    store
        .finish_owned(
            &task.id,
            task.claim_generation,
            TaskState::Failed,
            Some("EXHAUSTED"),
            Some((Stage::Advisory, "advisory blockers remain")),
            None,
        )
        .await
        .unwrap();
    let rows = store.list_notifications().await.unwrap();
    let strict = rows
        .iter()
        .find(|row| row.task_id == "TASK-STRICT" && row.event == "failed")
        .unwrap();
    assert!(strict.message.contains("Advisor status: EXHAUSTED"));
    assert!(strict.message.contains("Task outcome: EXHAUSTED"));
    assert!(strict.message.contains("attempt_budget"));
    assert!(strict.message.contains("stopped for review"));
    assert!(!strict.message.contains("Commit:"));

    // Advisor ERROR: timeout is reported with a safe cause.
    seed_task(&store, "alpha", "TASK-ERROR").await;
    let task = store.claim_next_task().await.unwrap().unwrap();
    record_failed_advisor_review(
        &store,
        &task.id,
        task.claim_generation,
        1,
        3,
        false,
        "timeout",
        "advisory reviewer timed out after 60s",
    )
    .await;
    store
        .finish_owned(
            &task.id,
            task.claim_generation,
            TaskState::Failed,
            Some("ERROR"),
            Some((Stage::Advisory, "advisory reviewer timed out after 60s")),
            None,
        )
        .await
        .unwrap();
    let rows = store.list_notifications().await.unwrap();
    let failed = rows
        .iter()
        .find(|row| row.task_id == "TASK-ERROR" && row.event == "failed")
        .unwrap();
    assert!(failed.message.contains("Advisor status: ERROR"));
    assert!(failed.message.contains("Task outcome: ERROR"));
    assert!(failed.message.contains("timeout"));
    assert!(failed.message.contains("reviewer timed out"));
    assert!(failed.message.contains("retry the task"));
    assert!(!failed.message.contains("Commit:"));

    // Ordinary unreviewed task keeps the existing completion message.
    seed_task(&store, "alpha", "TASK-PLAIN").await;
    let task = store.claim_next_task().await.unwrap().unwrap();
    store
        .finish_owned(
            &task.id,
            task.claim_generation,
            TaskState::Completed,
            Some("SUCCEEDED"),
            None,
            None,
        )
        .await
        .unwrap();
    let rows = store.list_notifications().await.unwrap();
    let plain = rows
        .iter()
        .find(|row| row.task_id == "TASK-PLAIN" && row.event == "completed")
        .unwrap();
    assert!(plain.message.contains("Task completed"));
    assert!(!plain.message.contains("Advisor status"));
}

#[tokio::test]
async fn advisor_outcome_and_lifecycle_event_selection_is_combined_and_opt_in() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = write_config(
        tmp.path(),
        "[notifications.telegram]\nenabled = true\nchat_id = \"42\"\nevents = [\"advisory_exhausted\"]\n",
    );
    let store = open_store(tmp.path(), &cfg).await;

    // Only advisory_exhausted selected: one advisory message, no terminal.
    seed_task(&store, "alpha", "TASK-ONLY").await;
    let task = store.claim_next_task().await.unwrap().unwrap();
    start_and_complete_review(
        &store,
        &task.id,
        task.claim_generation,
        1,
        1,
        false,
        1,
        1,
        "blockers",
        "EXHAUSTED",
        Some("both"),
        vec![advisor_finding("F1", "Still missing guard", Some("src/x.rs:1"), 1)],
        Vec::new(),
    )
    .await;
    store
        .finish_owned(
            &task.id,
            task.claim_generation,
            TaskState::Completed,
            Some("SUCCEEDED"),
            None,
            Some(&TaskEvidence {
                branch: None,
                commit: Some("abc9999".to_string()),
                workspace_path: None,
                validation_json: None,
                executor_output_tail: None,
            }),
        )
        .await
        .unwrap();
    let rows = store.list_notifications().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].event, "advisory_exhausted");
    assert_eq!(rows[0].run_number, Some(1));
    assert!(rows[0].message.contains("Advisor status: EXHAUSTED"));
    assert!(rows[0].message.contains("HCF committed with warnings"));
    assert!(rows[0].message.contains("factory show TASK-ONLY"));

    // Both terminal completed and advisory_exhausted: one combined message.
    let combined_cfg = write_config(
        tmp.path(),
        "[notifications.telegram]\nenabled = true\nchat_id = \"42\"\nevents = [\"completed\", \"advisory_exhausted\"]\n",
    );
    let store = open_store(tmp.path(), &combined_cfg).await;
    seed_task(&store, "alpha", "TASK-COMBINED").await;
    let task = store.claim_next_task().await.unwrap().unwrap();
    start_and_complete_review(
        &store,
        &task.id,
        task.claim_generation,
        1,
        1,
        false,
        1,
        1,
        "blockers",
        "EXHAUSTED",
        Some("round_budget"),
        vec![advisor_finding("F1", "Still missing guard", None, 1)],
        Vec::new(),
    )
    .await;
    store
        .finish_owned(
            &task.id,
            task.claim_generation,
            TaskState::Completed,
            Some("SUCCEEDED"),
            None,
            Some(&TaskEvidence {
                branch: None,
                commit: Some("abc0000".to_string()),
                workspace_path: None,
                validation_json: None,
                executor_output_tail: None,
            }),
        )
        .await
        .unwrap();
    let rows = store.list_notifications().await.unwrap();
    let combined: Vec<_> = rows
        .iter()
        .filter(|row| row.task_id == "TASK-COMBINED")
        .collect();
    assert_eq!(combined.len(), 1);
    assert_eq!(combined[0].event, "completed");
    assert!(combined[0].message.contains("Task completed"));
    assert!(combined[0].message.contains("Advisor status: EXHAUSTED"));

    // Intermediate events are opt-in; each committed round is distinct and
    // the last round never announces a repair.
    let lifecycle_cfg = write_config(
        tmp.path(),
        "[notifications.telegram]\nenabled = true\nchat_id = \"42\"\nevents = [\"advisory_started\", \"advisory_changes_requested\", \"advisory_approved\"]\n",
    );
    let store = open_store(tmp.path(), &lifecycle_cfg).await;
    seed_task(&store, "alpha", "TASK-ROUNDS").await;
    let task = store.claim_next_task().await.unwrap().unwrap();
    start_and_complete_review(
        &store,
        &task.id,
        task.claim_generation,
        1,
        2,
        false,
        1,
        1,
        "blockers",
        "IN_PROGRESS",
        None,
        vec![advisor_finding("F1", "Round one blocker", None, 1)],
        Vec::new(),
    )
    .await;
    assert!(store.set_validating_owned(&task.id, task.claim_generation).await.unwrap());
    assert!(store
        .set_running_for_repair_owned(
            &task.id,
            task.claim_generation,
            "advisory blockers on attempt 1/2; starting repair",
        )
        .await
        .unwrap());
    // Replayed repair transition (validation repair in the same round) must
    // not enqueue a duplicate changes-requested event.
    assert!(store.set_validating_owned(&task.id, task.claim_generation).await.unwrap());
    assert!(store
        .set_running_for_repair_owned(
            &task.id,
            task.claim_generation,
            "validation FAIL on attempt 1/2; starting repair",
        )
        .await
        .unwrap());
    start_and_complete_review(
        &store,
        &task.id,
        task.claim_generation,
        1,
        2,
        false,
        2,
        2,
        "blockers",
        "EXHAUSTED",
        Some("both"),
        Vec::new(),
        vec![NewAdvisorDecision {
            finding_key: "F1".to_string(),
            round_number: 2,
            decision: "unresolved".to_string(),
            reason: "still missing".to_string(),
        }],
    )
    .await;
    store
        .finish_owned(
            &task.id,
            task.claim_generation,
            TaskState::Completed,
            Some("SUCCEEDED"),
            None,
            None,
        )
        .await
        .unwrap();
    let rows = store.list_notifications().await.unwrap();
    let round_rows: Vec<_> = rows
        .iter()
        .filter(|row| row.task_id == "TASK-ROUNDS")
        .collect();
    let started: Vec<_> = round_rows
        .iter()
        .filter(|r| r.event == "advisory_started")
        .collect();
    let changes: Vec<_> = round_rows
        .iter()
        .filter(|r| r.event == "advisory_changes_requested")
        .collect();
    assert_eq!(started.len(), 2);
    assert_eq!(changes.len(), 1);
    assert_eq!(started[0].round_number, Some(1));
    assert_eq!(started[1].round_number, Some(2));
    assert!(started[0].message.contains("Round: 1/2"));
    assert!(started[0].message.contains("Rounds remaining: 1"));
    assert!(changes[0].message.contains("Round: 1/2"));
    assert!(changes[0].message.contains("Repair: HCF will run a repair attempt"));
    assert!(round_rows.iter().all(|row| row.event != "advisory_approved"));

    // Approved lifecycle message never claims a commit on its own.
    seed_task(&store, "alpha", "TASK-APPROVE-LIFE").await;
    let task = store.claim_next_task().await.unwrap().unwrap();
    start_and_complete_review(
        &store,
        &task.id,
        task.claim_generation,
        1,
        1,
        false,
        1,
        1,
        "approve",
        "APPROVED",
        None,
        Vec::new(),
        Vec::new(),
    )
    .await;
    let rows = store.list_notifications().await.unwrap();
    let approved = rows
        .iter()
        .find(|row| row.task_id == "TASK-APPROVE-LIFE" && row.event == "advisory_approved")
        .unwrap();
    assert!(approved.message.contains("Advisor approved"));
    assert!(approved.message.contains("approval alone does not create a commit"));
    assert!(!approved.message.contains("Commit:"));
}

#[tokio::test]
async fn advisor_notification_is_bounded_redacted_unicode_and_reference_rich() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = write_config(
        tmp.path(),
        "[secrets]\ninject = [\"ADVISOR_SECRET\"]\n\n[notifications.telegram]\nenabled = true\nchat_id = \"42\"\nevents = [\"completed\"]\n",
    );
    let creds = FakeCreds::with_token("synthetic-telegram-token");
    let secret = "advisor-outbox-synthetic-secret-777";
    creds
        .set("ADVISOR_SECRET", secret)
        .expect("test credential set");
    let store = Store::open(&tmp.path().join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(&cfg)
        .with_credentials(Arc::new(creds));
    seed_task(&store, "alpha", "TASK-LONG").await;
    let task = store.claim_next_task().await.unwrap().unwrap();
    let long_statement = format!(
        "{secret} {}",
        "违规 requirement statement ".repeat(40)
    );
    let mut findings = Vec::new();
    for index in 0..60 {
        findings.push(advisor_finding(
            &format!("F{}", index + 1),
            &format!("{long_statement} #{index}"),
            Some(&format!("路径/file-{index}.rs:{}", index + 1)),
            1,
        ));
    }
    start_and_complete_review(
        &store,
        &task.id,
        task.claim_generation,
        1,
        1,
        false,
        1,
        1,
        "blockers",
        "EXHAUSTED",
        Some("round_budget"),
        findings,
        Vec::new(),
    )
    .await;
    store
        .finish_owned(
            &task.id,
            task.claim_generation,
            TaskState::Completed,
            Some("SUCCEEDED"),
            None,
            Some(&TaskEvidence {
                branch: None,
                commit: Some("deadbee".to_string()),
                workspace_path: None,
                validation_json: None,
                executor_output_tail: None,
            }),
        )
        .await
        .unwrap();
    let rows = store.list_notifications().await.unwrap();
    assert_eq!(rows.len(), 1);
    let stored = &rows[0];
    assert!(
        stored.message.chars().count() <= factory::notifications::MAX_TELEGRAM_MESSAGE_CHARS,
        "stored message exceeded transport bound: {}",
        stored.message.chars().count()
    );
    assert!(!stored.message.contains(secret));
    assert!(stored.message.contains("[REDACTED]"));
    assert!(stored
        .message
        .contains("Blockers: 0 resolved, 60 remaining (60 total)"));
    assert!(stored.message.contains("Open findings omitted:"));
    assert!(stored.message.contains("factory show TASK-LONG"));
    assert!(stored.message.contains("F1"));

    // The dispatcher transmits the stored bounded, redacted payload.
    let sender = FakeSender::always_ok();
    let mut dispatcher = Dispatcher::with_dependencies(
        store.clone(),
        Arc::new(FakeCreds::with_token("synthetic-telegram-token")),
        sender.clone(),
    )
    .with_config_path(&cfg);
    dispatcher.tick().await.unwrap();
    let calls = sender.calls();
    assert_eq!(calls.len(), 1);
    let sent = &calls[0].2;
    assert!(sent.chars().count() <= factory::notifications::MAX_TELEGRAM_MESSAGE_CHARS);
    assert!(!sent.contains(secret));
    assert!(sent.contains("[REDACTED]"));
    assert!(sent.contains("Open findings omitted:"));
    assert!(sent.contains("factory show TASK-LONG"));
}

#[tokio::test]
async fn advisor_notifications_reject_stale_finalization_replay_and_preserve_retry_dispatch() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = write_config(
        tmp.path(),
        "[notifications.telegram]\nenabled = true\nchat_id = \"42\"\nevents = [\"completed\", \"failed\", \"advisory_started\", \"advisory_approved\", \"advisory_exhausted\"]\n",
    );
    let store = open_store(tmp.path(), &cfg).await;

    // Stale finalization is rejected without a notification or task change.
    seed_task(&store, "alpha", "TASK-STALE").await;
    let task = store.claim_next_task().await.unwrap().unwrap();
    start_and_complete_review(
        &store,
        &task.id,
        task.claim_generation,
        1,
        2,
        false,
        1,
        1,
        "approve",
        "APPROVED",
        None,
        Vec::new(),
        Vec::new(),
    )
    .await;
    let before = store.list_notifications().await.unwrap().len();
    let rejected = store
        .finish_owned(
            &task.id,
            task.claim_generation + 99,
            TaskState::Completed,
            Some("SUCCEEDED"),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(rejected, FinalizationOutcome::Rejected);
    assert_eq!(store.list_notifications().await.unwrap().len(), before);
    let still_running = store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(still_running.state, TaskState::Running);

    // Replay of review start/completion dedupes logical notifications.
    seed_task(&store, "alpha", "TASK-REPLAY").await;
    let task = store.claim_next_task().await.unwrap().unwrap();
    let run = store
        .get_or_create_advisor_run(
            &task.id,
            1,
            "IN_PROGRESS",
            Some("review"),
            "{}",
            2,
            false,
            "spec",
        )
        .await
        .unwrap();
    let start = NewAdvisorReviewStart {
        run_id: run.id,
        round_number: 1,
        mode: "discovery".to_string(),
        attempt_number: 1,
        started_at: "2026-01-01T00:00:00Z".to_string(),
        candidate_identity: "candidate-1".to_string(),
        spec_identity: "spec".to_string(),
        validation_json: None,
        context_json: None,
        repair_context_json: None,
    };
    let review_id = store
        .start_advisor_review(task.claim_generation, &task.id, &start)
        .await
        .unwrap()
        .unwrap();
    let _second_start = store
        .start_advisor_review(task.claim_generation, &task.id, &start)
        .await
        .unwrap()
        .unwrap();
    let completion = AdvisorReviewCompletion {
        run_id: run.id,
        review_id,
        verdict: "approve".to_string(),
        finished_at: "2026-01-01T00:01:00Z".to_string(),
        response_json: None,
        findings: Vec::new(),
        decisions: Vec::new(),
        resolved_finding_keys: Vec::new(),
        run_status: "APPROVED".to_string(),
        exhaustion_cause: None,
        run_finished_at: Some("2026-01-01T00:01:00Z".to_string()),
    };
    assert!(store
        .complete_advisor_review(task.claim_generation, &task.id, &completion)
        .await
        .unwrap());
    assert!(store
        .complete_advisor_review(task.claim_generation, &task.id, &completion)
        .await
        .unwrap());
    let rows = store.list_notifications().await.unwrap();
    assert_eq!(
        rows.iter()
            .filter(|row| row.task_id == "TASK-REPLAY" && row.event == "advisory_started")
            .count(),
        1
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row.task_id == "TASK-REPLAY" && row.event == "advisory_approved")
            .count(),
        1
    );

    // Delayed dispatch across a manual retry keeps the original run content,
    // preserves rate limiting and notifies the new valid run.
    sqlx::query("DELETE FROM notifications")
        .execute(store.pool())
        .await
        .unwrap();
    write_config(
        tmp.path(),
        "[notifications.telegram]\nenabled = true\nchat_id = \"42\"\nevents = [\"completed\", \"failed\", \"advisory_exhausted\"]\n",
    );
    seed_task(&store, "alpha", "TASK-RETRY").await;
    let task = store.claim_next_task().await.unwrap().unwrap();
    start_and_complete_review(
        &store,
        &task.id,
        task.claim_generation,
        1,
        1,
        true,
        1,
        1,
        "blockers",
        "EXHAUSTED",
        Some("round_budget"),
        vec![advisor_finding("F1", "First run blocker", None, 1)],
        Vec::new(),
    )
    .await;
    store
        .finish_owned(
            &task.id,
            task.claim_generation,
            TaskState::Failed,
            Some("EXHAUSTED"),
            Some((Stage::Advisory, "strict exhaustion")),
            None,
        )
        .await
        .unwrap();
    let first_rows = store.list_notifications().await.unwrap();
    let first = first_rows
        .iter()
        .find(|row| row.task_id == "TASK-RETRY" && row.event == "failed")
        .unwrap();
    let original_message = first.message.clone();
    assert_eq!(first.run_number, Some(1));
    assert!(original_message.contains("stopped for review"));

    // A later task/title change must not rewrite the pending notification.
    sqlx::query("UPDATE tasks SET title = ? WHERE id = ?")
        .bind("Renamed after notification")
        .bind(&task.id)
        .execute(store.pool())
        .await
        .unwrap();
    let retried = store.retry_task(&task.id, Some("owner retry")).await.unwrap();
    assert_eq!(retried.state, TaskState::Queued);
    let claimed = store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(claimed.id, "TASK-RETRY");
    start_and_complete_review(
        &store,
        &claimed.id,
        claimed.claim_generation,
        2,
        1,
        false,
        1,
        1,
        "blockers",
        "EXHAUSTED",
        Some("round_budget"),
        vec![advisor_finding("F1", "Second run blocker", None, 1)],
        Vec::new(),
    )
    .await;
    store
        .finish_owned(
            &claimed.id,
            claimed.claim_generation,
            TaskState::Completed,
            Some("SUCCEEDED"),
            None,
            Some(&TaskEvidence {
                branch: None,
                commit: Some("feed123".to_string()),
                workspace_path: None,
                validation_json: None,
                executor_output_tail: None,
            }),
        )
        .await
        .unwrap();
    let rows = store.list_notifications().await.unwrap();
    let retry_rows: Vec<_> = rows
        .iter()
        .filter(|row| {
            row.task_id == "TASK-RETRY"
                && matches!(row.event.as_str(), "completed" | "failed" | "advisory_exhausted" | "advisory_failed")
        })
        .collect();
    assert_eq!(retry_rows.len(), 2);
    assert_eq!(retry_rows[0].run_number, Some(1));
    assert_eq!(retry_rows[0].message, original_message);
    assert!(!retry_rows[0].message.contains("Renamed after notification"));
    assert_eq!(retry_rows[1].run_number, Some(2));
    assert_eq!(retry_rows[1].event, "completed");
    assert!(retry_rows[1].message.contains("HCF committed with warnings"));
    assert!(retry_rows[1].message.contains("Second run blocker"));

    let sender = FakeSender::with_responses(vec![
        Err(TelegramError {
            retry_after_secs: Some(7),
            message: "Telegram API error 429: rate limited".to_string(),
        }),
        Ok(()),
        Ok(()),
    ]);
    let mut dispatcher = Dispatcher::with_dependencies(
        store.clone(),
        Arc::new(FakeCreds::with_token("synthetic-telegram-token")),
        sender.clone(),
    )
    .with_config_path(&cfg);
    dispatcher.tick().await.unwrap();
    assert_eq!(sender.calls().len(), 2);
    let rows = store.list_notifications().await.unwrap();
    let first_row = rows
        .iter()
        .find(|row| row.task_id == "TASK-RETRY" && row.run_number == Some(1) && row.event == "failed")
        .unwrap();
    assert_eq!(first_row.status, "pending");
    assert_eq!(first_row.attempts, 1);
    let second_row = rows
        .iter()
        .find(|row| row.task_id == "TASK-RETRY" && row.run_number == Some(2) && row.event == "completed")
        .unwrap();
    assert_eq!(second_row.status, "delivered");

    sqlx::query("UPDATE notifications SET next_attempt_at = ? WHERE id = ?")
        .bind("2000-01-01T00:00:00.000Z")
        .bind(first_row.id)
        .execute(store.pool())
        .await
        .unwrap();
    dispatcher.tick().await.unwrap();
    assert_eq!(sender.calls().len(), 3);
    assert_eq!(sender.calls()[2].2, original_message);
    let rows = store.list_notifications().await.unwrap();
    let delivered_first = rows
        .iter()
        .find(|row| row.task_id == "TASK-RETRY" && row.run_number == Some(1) && row.event == "failed")
        .unwrap();
    assert_eq!(delivered_first.status, "delivered");
    assert_eq!(delivered_first.attempts, 2);
    let final_task = store.get_task("TASK-RETRY").await.unwrap().unwrap();
    assert_eq!(final_task.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(final_task.commit.as_deref(), Some("feed123"));

    // A rollback during a notification insert rejects the whole review
    // transition and leaves no orphaned review or outbox row.
    let rollback_tmp = tempfile::tempdir().unwrap();
    let rollback_cfg = write_config(
        rollback_tmp.path(),
        "[notifications.telegram]\nenabled = true\nchat_id = \"42\"\nevents = [\"advisory_started\"]\n",
    );
    let rollback_store = open_store(rollback_tmp.path(), &rollback_cfg).await;
    seed_task(&rollback_store, "alpha", "TASK-ROLLBACK").await;
    let rb_task = rollback_store.claim_next_task().await.unwrap().unwrap();
    let rb_run = rollback_store
        .get_or_create_advisor_run(
            &rb_task.id,
            1,
            "IN_PROGRESS",
            Some("review"),
            "{}",
            1,
            false,
            "spec",
        )
        .await
        .unwrap();
    sqlx::query("DROP TABLE notifications")
        .execute(rollback_store.pool())
        .await
        .unwrap();
    let err = rollback_store
        .start_advisor_review(
            rb_task.claim_generation,
            &rb_task.id,
            &NewAdvisorReviewStart {
                run_id: rb_run.id,
                round_number: 1,
                mode: "discovery".to_string(),
                attempt_number: 1,
                started_at: "2026-01-01T00:00:00Z".to_string(),
                candidate_identity: "candidate-1".to_string(),
                spec_identity: "spec".to_string(),
                validation_json: None,
                context_json: None,
                repair_context_json: None,
            },
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("notifications"), "{err}");
    assert!(rollback_store
        .advisor_reviews(rb_run.id)
        .await
        .unwrap()
        .is_empty());
    let rb_after = rollback_store
        .get_task("TASK-ROLLBACK")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rb_after.state, TaskState::Running);
}

#[tokio::test]
async fn http_sender_posts_send_message_and_hides_token_from_errors() {
    let (base, handle) = mock_telegram("200 OK", r#"{"ok":true,"result":{}}"#);
    HttpTelegramSender::with_api_base(base)
        .send_message("123:TOKEN", "42", "hello")
        .await
        .unwrap();
    let request = handle.join().unwrap();
    assert!(request.starts_with("POST /bot123:TOKEN/sendMessage "));
    assert!(request.contains("\"chat_id\":\"42\"") || request.contains("\"chat_id\":42"));
    assert!(request.contains("hello"));

    let (base, handle) = mock_telegram(
        "401 Unauthorized",
        r#"{"ok":false,"error_code":401,"description":"Unauthorized"}"#,
    );
    let err = HttpTelegramSender::with_api_base(base)
        .send_message("123:TOKEN", "42", "hello")
        .await
        .unwrap_err();
    let _ = handle.join().unwrap();
    assert!(!err.message.contains("123:TOKEN"));
    assert!(err.message.contains("Unauthorized"));
    assert!(err.retry_after_secs.is_none());

    let (base, handle) = mock_telegram(
        "429 Too Many Requests",
        r#"{"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{"retry_after":7}}"#,
    );
    let err = HttpTelegramSender::with_api_base(base)
        .send_message("123:TOKEN", "42", "hello")
        .await
        .unwrap_err();
    let _ = handle.join().unwrap();
    assert_eq!(err.retry_after_secs, Some(7));
    assert!(!err.message.contains("123:TOKEN"));
}
