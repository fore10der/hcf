//! Integration coverage for the harness-agnostic execution controller:
//! bounded execute/validate/repair loop, persistent and stateless sessions,
//! working-copy preservation, validation verdicts, Git safety, terminal
//! outcomes and lifecycle interactions.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use factory::error::{FactoryError, Result as FactoryResult};
use factory::executor::{CommandExecutor, ExecutionOutcome, ExecutionRequest, Executor};
use factory::git::Git;
use factory::lifecycle;
use factory::log_event::{LogKind, LogQuery};
use factory::orchestrator::Orchestrator;
use factory::projects::Projects;
use factory::secrets::{CredentialStore, SecretError};
use factory::storage::{display_state, Store, TaskRecord};
use factory::task::{Stage, TaskState};
use factory::worker::Worker;
use tokio::sync::Notify;

static FACTORY_HOME: LazyLock<PathBuf> = LazyLock::new(|| {
    let dir = std::env::temp_dir().join(format!("factory-controller-{}", std::process::id()));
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

fn git_fails(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
        .status
        .success()
        .eq(&false)
}

struct Case {
    _tmp: tempfile::TempDir,
    repo: PathBuf,
    store: Store,
    project_id: String,
}

fn build_config(
    max_attempts: u32,
    validation_commands: &[&str],
    validation_timeout: u64,
    runner: Option<&str>,
    session_block: &str,
    command: &str,
) -> String {
    let cmds = validation_commands
        .iter()
        .map(|c| format!("{:?}", c))
        .collect::<Vec<_>>()
        .join(", ");
    let session = if session_block.trim().is_empty() {
        String::new()
    } else {
        format!("\n[executor.session]\n{session_block}\n")
    };
    let runner_line = runner
        .map(|r| format!("runner = {r:?}\n"))
        .unwrap_or_default();
    format!(
        r#"
[project]
name = "{{NAME}}"
base_branch = "main"

[executor]
command = {command:?}
timeout_seconds = 30
max_attempts = {max_attempts}
{session}
[validation]
commands = [{cmds}]
timeout_seconds = {validation_timeout}
{runner_line}
[permissions]
allow = ["file_write", "network", "subprocess"]
"#
    )
}

async fn setup_with_config(config_template: &str, files: &[(&str, &str)]) -> Case {
    touch_factory_home();
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    for (name, content) in files {
        std::fs::write(repo.join(name), content).unwrap();
    }
    if files.is_empty() {
        std::fs::write(repo.join("README.md"), "base\n").unwrap();
    }
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base"]);

    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let name = format!("ctrl-{}-{}", std::process::id(), id);
    let config = config_template.replace("{NAME}", &name);
    let config_dir = repo.join(".factory");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("config.toml"), config).unwrap();

    let db_path = tmp.path().join("factory.db");
    let store = Store::open(&db_path)
        .await
        .unwrap()
        .with_machine_config_path(tmp.path().join("absent-machine.toml"));
    let projects = Projects::new(&store);
    let (parsed, created) = projects.init(&repo).await.unwrap();
    assert!(!created, "test wrote config before init");
    let project_id = slug::slugify(&parsed.project.name);
    Case {
        _tmp: tmp,
        repo,
        store,
        project_id,
    }
}

async fn setup(
    max_attempts: u32,
    validation_commands: &[&str],
    session_block: &str,
) -> Case {
    let config = build_config(
        max_attempts,
        validation_commands,
        10,
        None,
        session_block,
        "unused-agent",
    );
    setup_with_config(&config, &[]).await
}

async fn submit(case: &Case, title: &str, spec: &str) -> TaskRecord {
    Projects::new(&case.store)
        .submit(&case.project_id, title, spec)
        .await
        .unwrap()
}

async fn drive(case: &Case, executor: Arc<dyn Executor>) -> TaskRecord {
    let claimed = case.store.claim_next_task().await.unwrap().unwrap();
    let orch = Orchestrator::new(case.store.clone(), Git::new(), executor);
    orch.run_task(claimed.clone()).await.unwrap();
    case.store.get_task(&claimed.id).await.unwrap().unwrap()
}

fn ok(session_id: Option<String>) -> ExecutionOutcome {
    ExecutionOutcome {
        success: true,
        timed_out: false,
        exit_code: Some(0),
        output: "ok".to_string(),
        session_id,
    }
}

type Behavior =
    Box<dyn Fn(&ExecutionRequest) -> FactoryResult<ExecutionOutcome> + Send + Sync>;

#[derive(Clone)]
struct RecordedCall {
    task_id: String,
    attempt: u32,
    max_attempts: u32,
    specification: String,
    session_id: Option<String>,
    session_dir: PathBuf,
}

struct Gate {
    attempt: u32,
    armed: AtomicBool,
    started: Notify,
    release: Notify,
}

struct ScriptedExecutor {
    calls: Mutex<Vec<RecordedCall>>,
    behavior: Behavior,
    gate: Option<Arc<Gate>>,
}

impl ScriptedExecutor {
    fn new<F>(behavior: F) -> Arc<Self>
    where
        F: Fn(&ExecutionRequest) -> FactoryResult<ExecutionOutcome> + Send + Sync + 'static,
    {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            behavior: Box::new(behavior),
            gate: None,
        })
    }

    fn with_gate<F>(behavior: F, gate: Arc<Gate>) -> Arc<Self>
    where
        F: Fn(&ExecutionRequest) -> FactoryResult<ExecutionOutcome> + Send + Sync + 'static,
    {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            behavior: Box::new(behavior),
            gate: Some(gate),
        })
    }

    fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl Executor for ScriptedExecutor {
    async fn execute(&self, req: ExecutionRequest) -> FactoryResult<ExecutionOutcome> {
        self.calls.lock().unwrap().push(RecordedCall {
            task_id: req.task_id.clone(),
            attempt: req.attempt,
            max_attempts: req.max_attempts,
            specification: req.specification.clone(),
            session_id: req.session.session_id.clone(),
            session_dir: req.session.session_dir.clone(),
        });
        if let Some(gate) = &self.gate {
            if gate.attempt == req.attempt && gate.armed.swap(false, Ordering::SeqCst) {
                gate.started.notify_one();
                gate.release.notified().await;
            }
        }
        (self.behavior)(&req)
    }
}

/// Executor probe for worker concurrency: records call order, optionally
/// blocks calls until released, and tracks the simultaneous-execution peak.
struct ProbeExecutor {
    calls: Mutex<Vec<String>>,
    workdirs: Mutex<Vec<(String, PathBuf, PathBuf)>>,
    active: AtomicUsize,
    peak: AtomicUsize,
    release: Notify,
    released: AtomicBool,
    hold: Box<dyn Fn(&ExecutionRequest) -> bool + Send + Sync>,
    behavior: Behavior,
}

impl ProbeExecutor {
    fn new<F, G>(hold: F, behavior: G) -> Arc<Self>
    where
        F: Fn(&ExecutionRequest) -> bool + Send + Sync + 'static,
        G: Fn(&ExecutionRequest) -> FactoryResult<ExecutionOutcome> + Send + Sync + 'static,
    {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            workdirs: Mutex::new(Vec::new()),
            active: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            release: Notify::new(),
            released: AtomicBool::new(false),
            hold: Box::new(hold),
            behavior: Box::new(behavior),
        })
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    /// (task_id, worktree, session_dir) per executor call.
    fn calls_detail(&self) -> Vec<(String, PathBuf, PathBuf)> {
        self.workdirs.lock().unwrap().clone()
    }

    async fn wait_for_calls(&self, count: usize) {
        let started = std::time::Instant::now();
        loop {
            if self.calls.lock().unwrap().len() >= count {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "only {} executor calls arrived (expected {count})",
                self.calls.lock().unwrap().len()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn release_all(&self) {
        self.released.store(true, Ordering::SeqCst);
        self.release.notify_waiters();
    }
}

#[async_trait]
impl Executor for ProbeExecutor {
    async fn execute(&self, req: ExecutionRequest) -> FactoryResult<ExecutionOutcome> {
        self.calls.lock().unwrap().push(req.task_id.clone());
        self.workdirs.lock().unwrap().push((
            req.task_id.clone(),
            req.worktree.clone(),
            req.session.session_dir.clone(),
        ));
        if (self.hold)(&req) {
            let count = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(count, Ordering::SeqCst);
            loop {
                let mut notified = Box::pin(self.release.notified());
                notified.as_mut().enable();
                if self.released.load(Ordering::SeqCst) {
                    break;
                }
                notified.await;
            }
            self.active.fetch_sub(1, Ordering::SeqCst);
        }
        (self.behavior)(&req)
    }
}

fn succeed(req: &ExecutionRequest) -> FactoryResult<ExecutionOutcome> {
    std::fs::write(
        req.worktree.join(format!("{}.txt", req.task_id)),
        "work\n",
    )
    .unwrap();
    Ok(ok(None))
}

fn spawn_probe_worker(
    case: &Case,
    executor: Arc<ProbeExecutor>,
    limit: u32,
) -> (
    tokio::sync::broadcast::Sender<()>,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let orchestrator = Orchestrator::new(case.store.clone(), Git::new(), executor);
    let mut worker = Worker::new(orchestrator);
    worker.poll_interval = Duration::from_millis(20);
    worker.max_concurrent_tasks = limit;
    let (tx, rx) = tokio::sync::broadcast::channel::<()>(1);
    let handle = tokio::spawn(async move { worker.run(rx).await });
    (tx, handle)
}

async fn wait_for_state(store: &Store, id: &str, want: TaskState) {
    let started = std::time::Instant::now();
    loop {
        let task = store.get_task(id).await.unwrap().unwrap();
        if task.state == want {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "task {id} stuck in {:?}, wanted {want:?}",
            task.state
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn worktree_of(task: &TaskRecord) -> PathBuf {
    Path::new(task.workspace_path.as_deref().unwrap()).join("worktree")
}

fn validation_verdict(task: &TaskRecord) -> Option<String> {
    task.validation_json
        .as_deref()
        .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok())
        .and_then(|v| v.get("verdict").and_then(|v| v.as_str()).map(str::to_string))
}

#[tokio::test]
async fn ac1_first_validation_passes() {
    let case = setup(2, &["test -f good.txt"], "").await;
    let task = submit(&case, "Good", "# Spec\nImplement good.\n").await;
    let executor = ScriptedExecutor::new(|req| {
        std::fs::write(req.worktree.join("good.txt"), "good\n").unwrap();
        Ok(ok(None))
    });
    let done = drive(&case, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(display_state(&done), "completed");
    assert_eq!(done.attempts_used, 1);
    assert_eq!(done.max_attempts, Some(2));
    assert!(done.commit.is_some());
    assert!(!worktree_of(&done).exists());
    let branch = done.branch.as_ref().unwrap();
    assert_eq!(git(&case.repo, &["show", &format!("{branch}:good.txt")]), "good");
    assert_eq!(git(&case.repo, &["rev-list", "--count", &format!("main..{branch}")]), "1");
    assert_eq!(executor.calls().len(), 1);
    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].attempt_number, 1);
    assert_eq!(attempts[0].outcome, "SUCCEEDED");
    assert_eq!(attempts[0].validation_verdict.as_deref(), Some("PASS"));
}

#[tokio::test]
async fn ac2_repair_receives_feedback_and_commits_second_version() {
    let case = setup(2, &["test -f fixed.txt"], "").await;
    let task = submit(&case, "Repair", "# Spec\nImplement repair feature.\n").await;
    let executor = ScriptedExecutor::new(|req| {
        if req.attempt == 1 {
            std::fs::write(req.worktree.join("v1.txt"), "first\n").unwrap();
        } else {
            assert!(req.worktree.join("v1.txt").exists());
            assert!(req.specification.contains("Implement repair feature"));
            assert!(req.specification.contains("attempt 2 of 2"));
            assert!(req.specification.contains("test -f fixed.txt"));
            assert!(req.specification.contains("Do NOT weaken assertions"));
            std::fs::write(req.worktree.join("fixed.txt"), "fixed\n").unwrap();
        }
        Ok(ok(None))
    });
    let done = drive(&case, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(executor.calls().len(), 2);
    let branch = done.branch.as_ref().unwrap();
    assert_eq!(git(&case.repo, &["show", &format!("{branch}:v1.txt")]), "first");
    assert_eq!(git(&case.repo, &["show", &format!("{branch}:fixed.txt")]), "fixed");
    assert_eq!(git(&case.repo, &["rev-list", "--count", &format!("main..{branch}")]), "1");
    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].validation_verdict.as_deref(), Some("FAIL"));
    assert_eq!(attempts[1].validation_verdict.as_deref(), Some("PASS"));
}

#[tokio::test]
async fn ac3_exhaustion_preserves_latest_work_and_report() {
    let case = setup(2, &["test -f never.txt"], "").await;
    let task = submit(&case, "Exhaust", "# Spec\nNever passes.\n").await;
    let executor = ScriptedExecutor::new(|req| {
        std::fs::write(req.worktree.join(format!("attempt{}.txt", req.attempt)), "work").unwrap();
        Ok(ok(None))
    });
    let done = drive(&case, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("EXHAUSTED"));
    assert_eq!(display_state(&done), "failed");
    assert_eq!(done.failure_stage, Some(Stage::Validation));
    assert_eq!(done.attempts_used, 2);
    assert_eq!(executor.calls().len(), 2, "no third execution");
    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts.len(), 2);
    assert!(attempts.iter().all(|a| a.validation_verdict.as_deref() == Some("FAIL")));
    let wt = worktree_of(&done);
    assert!(wt.join("attempt1.txt").exists());
    assert!(wt.join("attempt2.txt").exists());
    let branch = done.branch.as_ref().unwrap();
    assert_eq!(git(&case.repo, &["rev-list", "--count", &format!("main..{branch}")]), "0");
    assert_eq!(validation_verdict(&done).as_deref(), Some("FAIL"));
}

#[tokio::test]
async fn ac4_validation_timeout_is_error_without_repair() {
    let config = build_config(2, &["sleep 10"], 1, None, "", "unused-agent");
    let case = setup_with_config(&config, &[]).await;
    let task = submit(&case, "Timeout", "# Spec\nTimeout.\n").await;
    let executor = ScriptedExecutor::new(|req| {
        std::fs::write(req.worktree.join("work.txt"), "work").unwrap();
        Ok(ok(None))
    });
    let started = std::time::Instant::now();
    let done = drive(&case, executor.clone()).await;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(done.outcome.as_deref(), Some("ERROR"));
    assert_eq!(done.failure_stage, Some(Stage::Validation));
    assert_eq!(executor.calls().len(), 1);
    assert!(worktree_of(&done).exists());
    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].validation_verdict.as_deref(), Some("ERROR"));
    assert!(attempts[0]
        .error_detail
        .as_deref()
        .unwrap()
        .contains("timed out"));
}

#[tokio::test]
async fn ac5_executor_failure_before_validation_stops() {
    let case = setup(
        2,
        &["printf 'run\\n' >> validation-runs.log; test -f fixed.txt"],
        "",
    )
    .await;
    let task = submit(&case, "Startup", "# Spec\nStartup failure.\n").await;
    let executor = ScriptedExecutor::new(|req| {
        if req.attempt == 1 {
            std::fs::write(req.worktree.join("v1.txt"), "v1").unwrap();
            Ok(ok(None))
        } else {
            Err(FactoryError::ExecutorStartup {
                command: "broken".into(),
                message: "cannot spawn".into(),
            })
        }
    });
    let done = drive(&case, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("ERROR"));
    assert_eq!(done.failure_stage, Some(Stage::ExecutorStartup));
    assert_eq!(executor.calls().len(), 2);
    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].validation_verdict.as_deref(), Some("FAIL"));
    assert_eq!(attempts[1].validation_verdict, None);
    let runs = std::fs::read_to_string(worktree_of(&done).join("validation-runs.log")).unwrap();
    assert_eq!(runs.lines().count(), 1, "validation must not rerun after executor failure");
    assert!(worktree_of(&done).join("v1.txt").exists());
    assert!(done.commit.is_none());
}

#[tokio::test]
async fn ac6_empty_validation_skips_and_commits() {
    let case = setup(2, &[], "").await;
    let task = submit(&case, "Skip", "# Spec\nSkip validation.\n").await;
    let executor = ScriptedExecutor::new(|req| {
        std::fs::write(req.worktree.join("good.txt"), "good").unwrap();
        Ok(ok(None))
    });
    let done = drive(&case, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert!(done.commit.is_some());
    assert_eq!(executor.calls().len(), 1);
    let report: serde_json::Value =
        serde_json::from_str(done.validation_json.as_deref().unwrap()).unwrap();
    assert_eq!(report["skipped"], true);
    assert!(report["verdict"].is_null());
    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts[0].validation_verdict.as_deref(), Some("SKIPPED"));
}

#[tokio::test]
async fn ac7_zero_tests_is_error() {
    let config = build_config(
        2,
        &["printf 'test result: ok. 0 passed; 0 failed; 0 ignored;\\n'"],
        10,
        Some("cargo"),
        "",
        "unused-agent",
    );
    let case = setup_with_config(&config, &[]).await;
    let task = submit(&case, "Zero", "# Spec\nZero tests.\n").await;
    let executor = ScriptedExecutor::new(|req| {
        std::fs::write(req.worktree.join("work.txt"), "work").unwrap();
        Ok(ok(None))
    });
    let done = drive(&case, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("ERROR"));
    assert_eq!(done.failure_stage, Some(Stage::Validation));
    assert_eq!(executor.calls().len(), 1);
    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts[0].validation_verdict.as_deref(), Some("ERROR"));
}

#[tokio::test]
async fn ac8_passed_text_does_not_override_verdict() {
    let script = "if [ -f fixed.txt ]; then printf 'all tests passed\\n'; exit 0; else printf 'all tests passed\\n'; exit 1; fi";
    let case = setup(2, &[script], "").await;
    let task = submit(&case, "PassedText", "# Spec\nPassed text.\n").await;
    let executor = ScriptedExecutor::new(|req| {
        if req.attempt == 1 {
            std::fs::write(req.worktree.join("other.txt"), "x").unwrap();
        } else {
            std::fs::write(req.worktree.join("fixed.txt"), "x").unwrap();
        }
        Ok(ok(None))
    });
    let done = drive(&case, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(executor.calls().len(), 2);
    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts[0].validation_verdict.as_deref(), Some("FAIL"));
    assert_eq!(attempts[1].validation_verdict.as_deref(), Some("PASS"));
}

#[tokio::test]
async fn ac9_repair_preserves_added_modified_deleted_files() {
    let config = build_config(
        2,
        &["test -f added.txt && test ! -f remove.txt && grep -q modified modify.txt && test -f final.txt"],
        10,
        None,
        "",
        "unused-agent",
    );
    let case = setup_with_config(
        &config,
        &[("modify.txt", "original\n"), ("remove.txt", "delete me\n")],
    )
    .await;
    let task = submit(&case, "Preserve", "# Spec\nPreserve edits.\n").await;
    let executor = ScriptedExecutor::new(|req| {
        if req.attempt == 1 {
            std::fs::write(req.worktree.join("modify.txt"), "modified\n").unwrap();
            std::fs::write(req.worktree.join("added.txt"), "new\n").unwrap();
            std::fs::remove_file(req.worktree.join("remove.txt")).unwrap();
        } else {
            assert_eq!(
                std::fs::read_to_string(req.worktree.join("modify.txt")).unwrap(),
                "modified\n"
            );
            assert_eq!(
                std::fs::read_to_string(req.worktree.join("added.txt")).unwrap(),
                "new\n"
            );
            assert!(!req.worktree.join("remove.txt").exists());
            std::fs::write(req.worktree.join("final.txt"), "final\n").unwrap();
        }
        Ok(ok(None))
    });
    let done = drive(&case, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(executor.calls().len(), 2);
    let branch = done.branch.as_ref().unwrap();
    assert_eq!(git(&case.repo, &["show", &format!("{branch}:modify.txt")]), "modified");
    assert_eq!(git(&case.repo, &["show", &format!("{branch}:added.txt")]), "new");
    assert_eq!(git(&case.repo, &["show", &format!("{branch}:final.txt")]), "final");
    assert!(git_fails(&case.repo, &["cat-file", "-e", &format!("{branch}:remove.txt")]));
    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts.len(), 2);
}

#[tokio::test]
async fn ac10_persistent_executor_resumes_exact_session() {
    let case = setup(
        2,
        &["test -f fixed.txt"],
        "mode = \"persistent\"\nstart_args = \"--start\"\nresume_args = \"--resume\"",
    )
    .await;
    let task = submit(&case, "Persistent", "# Spec\nPersistent session.\n").await;
    let executor = ScriptedExecutor::new(|req| {
        if req.attempt == 1 {
            assert_eq!(req.session.session_id, None);
            std::fs::write(req.worktree.join("v1.txt"), "v1").unwrap();
            Ok(ok(Some("conversation-123".to_string())))
        } else {
            assert_eq!(req.session.session_id.as_deref(), Some("conversation-123"));
            assert!(req.specification.contains("test -f fixed.txt"));
            std::fs::write(req.worktree.join("fixed.txt"), "ok").unwrap();
            Ok(ok(Some("conversation-123".to_string())))
        }
    });
    let done = drive(&case, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(executor.calls().len(), 2);
    assert_eq!(executor.calls()[1].session_id.as_deref(), Some("conversation-123"));
    assert_eq!(done.session_id.as_deref(), Some("conversation-123"));
    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts[0].session_id.as_deref(), Some("conversation-123"));
    assert_eq!(attempts[1].session_id.as_deref(), Some("conversation-123"));
}

#[tokio::test]
async fn ac11_stateless_repair_gets_requirements_and_feedback() {
    let case = setup(2, &["test -f fixed.txt"], "mode = \"stateless\"").await;
    let _task = submit(&case, "Stateless", "# Spec\nStateless original requirements.\n").await;
    let executor = ScriptedExecutor::new(|req| {
        if req.attempt == 1 {
            assert_eq!(req.session.session_id, None);
            std::fs::write(req.worktree.join("v1.txt"), "v1").unwrap();
        } else {
            assert_eq!(req.session.session_id, None);
            assert!(req.specification.contains("Stateless original requirements"));
            assert!(req.specification.contains("test -f fixed.txt"));
            assert!(req.specification.contains("attempt 2 of 2"));
            assert!(req.specification.contains("fresh stateless"));
            std::fs::write(req.worktree.join("fixed.txt"), "ok").unwrap();
        }
        Ok(ok(None))
    });
    let done = drive(&case, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(executor.calls().len(), 2);
    assert!(executor.calls().iter().all(|c| c.session_id.is_none()));
}

#[tokio::test]
async fn ac12_two_tasks_are_isolated() {
    let case = setup(2, &["test -f fixed.txt"], "").await;
    let _t1 = submit(&case, "Task One", "# Spec\nFirst task specification.\n").await;
    let _t2 = submit(&case, "Task Two", "# Spec\nSecond task specification.\n").await;
    let executor = ScriptedExecutor::new(|req| {
        if req.task_id == "TASK-002" {
            std::fs::write(req.worktree.join("task2.txt"), "two").unwrap();
            return Ok(ok(Some("session-task-2".to_string())));
        }
        if req.attempt == 1 {
            std::fs::write(req.worktree.join("task1.txt"), "one").unwrap();
            Ok(ok(Some("session-task-1".to_string())))
        } else {
            std::fs::write(req.worktree.join("fixed.txt"), "ok").unwrap();
            Ok(ok(Some("session-task-1".to_string())))
        }
    });
    let done1 = drive(&case, executor.clone()).await;
    let done2 = drive(&case, executor.clone()).await;
    assert_eq!(done1.id, "TASK-001");
    assert_eq!(done2.id, "TASK-002");
    assert_eq!(done1.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(done2.outcome.as_deref(), Some("EXHAUSTED"));
    assert_ne!(done1.branch, done2.branch);
    assert_ne!(done1.workspace_path, done2.workspace_path);
    assert_ne!(done1.session_id.as_deref(), done2.session_id.as_deref());
    let calls = executor.calls();
    let t1: Vec<_> = calls.iter().filter(|c| c.task_id == "TASK-001").collect();
    let t2: Vec<_> = calls.iter().filter(|c| c.task_id == "TASK-002").collect();
    assert_eq!(t1.len(), 2);
    assert_eq!(t2.len(), 2);
    assert!(t1.iter().all(|c| c.specification.contains("First task specification")));
    assert!(t1.iter().all(|c| !c.specification.contains("Second task specification")));
    assert!(t2.iter().all(|c| c.specification.contains("Second task specification")));
    assert!(t2.iter().all(|c| !c.specification.contains("First task specification")));
    assert_ne!(t1[0].session_dir, t2[0].session_dir);
    assert!(worktree_of(&done2).join("task2.txt").exists());
    assert!(!worktree_of(&done1).exists());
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

fn command_executor(tmp: &Path) -> CommandExecutor {
    CommandExecutor::with_machine_config(
        Arc::new(NoCreds),
        tmp.join("absent-machine.toml"),
    )
    .with_task_logs_dir(tmp.join("task-logs"))
}

#[tokio::test]
async fn ac13_custom_command_executor_completes_loop() {
    touch_factory_home();
    let script_dir = tempfile::tempdir().unwrap();
    let script = script_dir.path().join("custom-agent.sh");
    std::fs::write(
        &script,
        r#"#!/bin/sh
input=$(cat)
printf '%s' "$#" > argcount.txt
if [ -f fixed.txt ]; then
  printf '%s' "$input" > final-prompt.txt
  exit 0
fi
if [ -f working.txt ]; then
  printf '%s' "$input" > repair-prompt.txt
  printf 'fixed' > fixed.txt
else
  printf '%s' "$input" > initial-prompt.txt
  printf 'work' > working.txt
fi
"#,
    )
    .unwrap();
    let command = format!("sh {}", factory::executor::shell_quote(&script.to_string_lossy()));
    let config = build_config(
        2,
        &["test -f fixed.txt"],
        10,
        None,
        "mode = \"stateless\"",
        &command,
    );
    let case = setup_with_config(&config, &[]).await;
    let task = submit(&case, "Custom", "# Spec\nCustom executor spec.\n").await;
    let executor: Arc<dyn Executor> = Arc::new(command_executor(case._tmp.path()));
    let done = drive(&case, executor).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    let branch = done.branch.as_ref().unwrap();
    assert_eq!(git(&case.repo, &["show", &format!("{branch}:argcount.txt")]), "0");
    assert_eq!(git(&case.repo, &["show", &format!("{branch}:working.txt")]), "work");
    assert_eq!(git(&case.repo, &["show", &format!("{branch}:fixed.txt")]), "fixed");
    let repair_prompt = git(&case.repo, &["show", &format!("{branch}:repair-prompt.txt")]);
    assert!(repair_prompt.contains("Custom executor spec"));
    assert!(repair_prompt.contains("test -f fixed.txt"));
    assert!(repair_prompt.contains("attempt 2 of 2"));
    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts.len(), 2);
}

#[tokio::test]
async fn ac14_custom_persistent_session_continuity() {
    touch_factory_home();
    let script_dir = tempfile::tempdir().unwrap();
    let script = script_dir.path().join("persistent-agent.sh");
    std::fs::write(
        &script,
        r#"#!/bin/sh
input=$(cat)
case "$1" in
  --start=*)
    dir=${1#--start=}
    mkdir -p "$dir"
    printf 'INITIAL\n%s\n' "$input" > "$dir/conv.session"
    printf 'work' > working.txt
    ;;
  --resume=*)
    path=${1#--resume=}
    if [ ! -f "$path" ]; then
      echo "missing session" >&2
      exit 7
    fi
    printf 'REPAIR\n%s\n' "$input" >> "$path"
    printf 'fixed' > fixed.txt
    ;;
  *)
    echo "unexpected arguments: $*" >&2
    exit 8
    ;;
esac
"#,
    )
    .unwrap();
    let command = format!("sh {}", factory::executor::shell_quote(&script.to_string_lossy()));
    let session_block = r#"mode = "persistent"
start_args = '--start="$FACTORY_SESSION_DIR"'
resume_args = '--resume="$FACTORY_SESSION_PATH"'"#;
    let config = build_config(
        2,
        &["test -f fixed.txt"],
        10,
        None,
        session_block,
        &command,
    );
    let case = setup_with_config(&config, &[]).await;
    let task = submit(&case, "Persist", "# Spec\nPersistent custom spec.\n").await;
    let executor: Arc<dyn Executor> = Arc::new(command_executor(case._tmp.path()));
    let done = drive(&case, executor).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    let session_path = done.session_id.clone().expect("session recorded");
    assert!(Path::new(&session_path).exists());
    let session_text = std::fs::read_to_string(&session_path).unwrap();
    assert!(session_text.contains("INITIAL"));
    assert!(session_text.contains("REPAIR"));
    assert!(session_text.contains("Persistent custom spec"));
    assert!(session_text.contains("test -f fixed.txt"));
    assert_eq!(done.attempts_used, 2);
    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts[0].validation_verdict.as_deref(), Some("FAIL"));
    assert_eq!(attempts[1].validation_verdict.as_deref(), Some("PASS"));
}

#[tokio::test]
async fn ac15_missing_persistent_session_stops_with_error() {
    touch_factory_home();
    let script_dir = tempfile::tempdir().unwrap();
    let script = script_dir.path().join("persistent-agent.sh");
    std::fs::write(
        &script,
        r#"#!/bin/sh
input=$(cat)
case "$1" in
  --start=*)
    dir=${1#--start=}
    mkdir -p "$dir"
    printf 'INITIAL\n%s\n' "$input" > "$dir/conv.session"
    printf 'work' > working.txt
    ;;
  --resume=*)
    path=${1#--resume=}
    printf 'REPAIR\n%s\n' "$input" >> "$path"
    printf 'fixed' > fixed.txt
    ;;
  *)
    exit 8
    ;;
esac
"#,
    )
    .unwrap();
    let command = format!("sh {}", factory::executor::shell_quote(&script.to_string_lossy()));
    let session_block = r#"mode = "persistent"
start_args = '--start="$FACTORY_SESSION_DIR"'
resume_args = '--resume="$FACTORY_SESSION_PATH"'"#;
    let validation = "if [ -f fixed.txt ]; then exit 0; else rm -rf ../session; exit 1; fi";
    let config = build_config(2, &[validation], 10, None, session_block, &command);
    let case = setup_with_config(&config, &[]).await;
    let task = submit(&case, "Missing", "# Spec\nMissing session.\n").await;
    let executor: Arc<dyn Executor> = Arc::new(command_executor(case._tmp.path()));
    let done = drive(&case, executor).await;
    assert_eq!(done.outcome.as_deref(), Some("ERROR"));
    assert_eq!(done.failure_stage, Some(Stage::Session));
    assert!(done
        .failure_detail
        .as_deref()
        .unwrap()
        .contains("cannot restore required persistent session"));
    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].validation_verdict.as_deref(), Some("FAIL"));
    assert_eq!(attempts[1].validation_verdict, None);
    assert_eq!(attempts[1].outcome, "ERROR");
    assert!(worktree_of(&done).join("working.txt").exists());
    assert!(!worktree_of(&done).join("fixed.txt").exists());
    assert!(done.commit.is_none());
    let session_dir = Path::new(done.workspace_path.as_deref().unwrap()).join("session");
    assert!(!session_dir.exists(), "no unrelated replacement session may start");
}

#[tokio::test]
async fn ac16_executor_git_history_change_stops_without_commit() {
    let case = setup(2, &["test -f fixed.txt"], "").await;
    let _task = submit(&case, "GitViolation", "# Spec\nDo not touch git.\n").await;
    let executor = ScriptedExecutor::new(|req| {
        std::fs::write(req.worktree.join("evil.txt"), "evil").unwrap();
        git(&req.worktree, &["add", "-A"]);
        git(
            &req.worktree,
            &["-c", "user.name=Evil", "-c", "user.email=e@x", "commit", "-qm", "evil"],
        );
        Ok(ok(None))
    });
    let done = drive(&case, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("ERROR"));
    assert_eq!(done.failure_stage, Some(Stage::ChangeVerification));
    assert!(done
        .failure_detail
        .as_deref()
        .unwrap()
        .contains("Executor modified Git history"));
    let branch = done.branch.as_ref().unwrap();
    assert_eq!(git(&case.repo, &["rev-list", "--count", &format!("main..{branch}")]), "1");
    let message = git(&case.repo, &["log", "-1", "--format=%s", branch]);
    assert_eq!(message, "evil");
    assert!(!message.starts_with("factory("), "Factory must not create an implementation commit");
    assert_eq!(executor.calls().len(), 1);
    assert_eq!(done.commit, None);
}

#[tokio::test]
async fn ac20_legacy_config_without_new_fields_still_runs() {
    let legacy = r#"
[project]
name = "{NAME}"
base_branch = "main"

[executor]
command = "unused-agent"

[validation]
commands = ["test -f done.txt"]
"#;
    let case = setup_with_config(legacy, &[]).await;
    let task = submit(&case, "Legacy", "# Spec\nLegacy config.\n").await;
    let executor = ScriptedExecutor::new(|req| {
        std::fs::write(req.worktree.join("done.txt"), "done").unwrap();
        Ok(ok(None))
    });
    let done = drive(&case, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(executor.calls().len(), 1);
    assert_eq!(executor.calls()[0].max_attempts, 10);
    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts.len(), 1);
}

#[tokio::test]
async fn ac22_pause_resume_preserves_session_and_attempt_progress() {
    let case = setup(
        3,
        &["test -f fixed.txt"],
        "mode = \"persistent\"\nstart_args = \"--start\"\nresume_args = \"--resume\"",
    )
    .await;
    let task = submit(&case, "PauseResume", "# Spec\nPause and resume.\n").await;
    let gate = Arc::new(Gate {
        attempt: 2,
        armed: AtomicBool::new(true),
        started: Notify::new(),
        release: Notify::new(),
    });
    let second_attempt_calls = Arc::new(AtomicUsize::new(0));
    let executor = {
        let second_attempt_calls = second_attempt_calls.clone();
        ScriptedExecutor::with_gate(
            move |req| {
                if req.attempt == 1 {
                    std::fs::write(req.worktree.join("working.txt"), "w").unwrap();
                    Ok(ok(Some("persist-session".to_string())))
                } else {
                    assert_eq!(req.session.session_id.as_deref(), Some("persist-session"));
                    let n = second_attempt_calls.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        std::fs::write(req.worktree.join("attempt2-partial.txt"), "partial")
                            .unwrap();
                    } else {
                        std::fs::write(req.worktree.join("fixed.txt"), "fixed").unwrap();
                    }
                    Ok(ok(Some("persist-session".to_string())))
                }
            },
            gate.clone(),
        )
    };
    let store = case.store.clone();
    let orchestrator = Orchestrator::new(store.clone(), Git::new(), executor.clone());
    let claimed = store.claim_next_task().await.unwrap().unwrap();
    let run_handle = tokio::spawn(async move {
        orchestrator.run_task(claimed).await.unwrap();
    });

    gate.started.notified().await;
    let paused = lifecycle::pause(&store, &task.id).await.unwrap();
    assert_eq!(paused.state, TaskState::Paused);
    gate.release.notify_one();
    run_handle.await.unwrap();

    let parked = store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(parked.state, TaskState::Paused);
    assert_eq!(parked.attempts_used, 1);
    assert_eq!(parked.session_id.as_deref(), Some("persist-session"));
    assert!(parked.validation_json.is_some());
    let wt = worktree_of(&parked);
    assert!(wt.join("working.txt").exists());
    assert!(wt.join("attempt2-partial.txt").exists());

    let resumed = lifecycle::resume(&store, &task.id).await.unwrap();
    assert_eq!(resumed.state, TaskState::Queued);
    let claimed = store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(claimed.id, task.id);
    let orch = Orchestrator::new(store.clone(), Git::new(), executor.clone());
    orch.run_task(claimed).await.unwrap();
    let done = store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(done.attempts_used, 2);
    let calls = executor.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[2].attempt, 2);
    assert_eq!(calls[2].session_id.as_deref(), Some("persist-session"));
    assert!(calls[2].specification.contains("test -f fixed.txt"));
    let attempts = store.task_attempts(&task.id).await.unwrap();
    // attempt 1 FAIL, interrupted attempt 2 not recorded, resumed attempt 2 PASS
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].validation_verdict.as_deref(), Some("FAIL"));
    assert_eq!(attempts[1].attempt_number, 2);
    assert_eq!(attempts[1].validation_verdict.as_deref(), Some("PASS"));
}

#[tokio::test]
async fn ac23_retry_exhausted_starts_fresh_budget_and_session_keeps_worktree() {
    let case = setup(
        1,
        &["test -f fixed.txt"],
        "mode = \"persistent\"\nstart_args = \"--start\"\nresume_args = \"--resume\"",
    )
    .await;
    let task = submit(&case, "Retry", "# Spec\nRetry after exhaustion.\n").await;
    // Distinguish the first budget from the retried budget via an external
    // marker; the working-copy assertions happen inside the fake executor.
    let marker = case._tmp.path().join("retry-marker");
    let executor = {
        let marker = marker.clone();
        ScriptedExecutor::new(move |req| {
            if !marker.exists() {
                std::fs::write(&marker, "1").unwrap();
                assert_eq!(req.session.session_id, None);
                assert!(!req.specification.contains("# Manual retry"));
                std::fs::write(req.worktree.join("old.txt"), "old").unwrap();
                Ok(ok(Some("old-session".to_string())))
            } else {
                assert_eq!(req.session.session_id, None, "retry starts a fresh session");
                assert_eq!(req.attempt, 1);
                assert!(req.specification.contains("previous run was aborted"));
                assert!(req.specification.contains("uncommitted changes and untracked files"));
                assert!(req.specification.contains("Retry after exhaustion."));
                let saved = std::fs::read_to_string(&req.spec_path).unwrap();
                assert!(!saved.contains("# Manual retry"));
                assert!(req.worktree.join("old.txt").exists(), "working copy preserved");
                std::fs::write(req.worktree.join("fixed.txt"), "fixed").unwrap();
                Ok(ok(Some("new-session".to_string())))
            }
        })
    };
    let exhausted = drive(&case, executor.clone()).await;
    assert_eq!(exhausted.outcome.as_deref(), Some("EXHAUSTED"));
    assert_eq!(exhausted.attempts_used, 1);
    assert_eq!(exhausted.session_id.as_deref(), Some("old-session"));
    assert!(worktree_of(&exhausted).join("old.txt").exists());

    let requeued = lifecycle::retry(&case.store, &task.id).await.unwrap();
    assert_eq!(requeued.state, TaskState::Queued);
    assert_eq!(requeued.attempts_used, 0);
    assert_eq!(requeued.session_id, None);
    assert!(requeued.validation_json.is_none());
    assert!(worktree_of(&requeued).join("old.txt").exists());

    let done = drive(&case, executor.clone()).await;
    assert_eq!(
        done.outcome.as_deref(),
        Some("SUCCEEDED"),
        "outcome={:?} failure={:?}/{:?} attempts={:?}",
        done.outcome,
        done.failure_stage,
        done.failure_detail,
        case.store.task_attempts(&task.id).await.unwrap()
    );
    assert_eq!(done.attempts_used, 1);
    assert_eq!(done.session_id.as_deref(), Some("new-session"));
    assert_eq!(executor.calls().len(), 2);
    assert_eq!(executor.calls()[1].session_id, None);
    let branch = done.branch.as_ref().unwrap();
    assert_eq!(git(&case.repo, &["show", &format!("{branch}:old.txt")]), "old");
    assert_eq!(git(&case.repo, &["show", &format!("{branch}:fixed.txt")]), "fixed");
    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].validation_verdict.as_deref(), Some("FAIL"));
    assert_eq!(attempts[1].validation_verdict.as_deref(), Some("PASS"));
}

#[tokio::test]
async fn intermediate_repairable_failures_do_not_notify_terminal_failure() {
    let case = setup(2, &["test -f fixed.txt"], "").await;
    let submitted = submit(&case, "Notify", "# Spec\nNotify.\n").await;
    let machine_config = case._tmp.path().join("machine.toml");
    std::fs::write(
        &machine_config,
        "[notifications.telegram]\nenabled = true\nchat_id = \"123\"\n",
    )
    .unwrap();
    let store = Store::open(&case._tmp.path().join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(&machine_config);
    let task = store.claim_next_task().await.unwrap().unwrap();
    let executor = ScriptedExecutor::new(|req| {
        if req.attempt == 1 {
            std::fs::write(req.worktree.join("v1.txt"), "v1").unwrap();
        } else {
            std::fs::write(req.worktree.join("fixed.txt"), "fixed").unwrap();
        }
        Ok(ok(None))
    });
    let orch = Orchestrator::new(store.clone(), Git::new(), executor);
    orch.run_task(task).await.unwrap();
    let done = store.get_task(&submitted.id).await.unwrap().unwrap();
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    let notes = store.list_notifications().await.unwrap();
    assert!(!notes.iter().any(|n| n.event == "failed"), "{notes:?}");
    assert!(notes.iter().any(|n| n.event == "completed"), "{notes:?}");
    assert_eq!(
        notes.iter().filter(|n| n.event == "running").count(),
        1,
        "repair loop must not re-emit running notifications"
    );
}

#[tokio::test]
async fn ac24_task_history_has_attempts_and_validation_outcomes() {
    let case = setup(2, &["test -f fixed.txt"], "").await;
    let task = submit(&case, "History", "# Spec\nHistory.\n").await;
    let executor = ScriptedExecutor::new(|req| {
        if req.attempt == 1 {
            std::fs::write(req.worktree.join("v1.txt"), "v1").unwrap();
        } else {
            std::fs::write(req.worktree.join("fixed.txt"), "fixed").unwrap();
        }
        Ok(ok(None))
    });
    let done = drive(&case, executor).await;
    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].outcome, "FAILED");
    assert_eq!(attempts[0].validation_verdict.as_deref(), Some("FAIL"));
    assert!(attempts[0].validation_json.is_some());
    assert_eq!(attempts[1].outcome, "SUCCEEDED");
    assert_eq!(attempts[1].validation_verdict.as_deref(), Some("PASS"));
    assert_eq!(done.attempts_used, 2);
    assert_eq!(done.max_attempts, Some(2));
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    let events = case.store.task_events(&task.id).await.unwrap();
    assert!(events.iter().any(|e| e.kind == "attempt_started"));
    assert!(events.iter().any(|e| e.kind == "attempt_finished"));
}

#[tokio::test]
async fn permission_related_output_does_not_fail_executor_or_skip_validation() {
    let script_dir = tempfile::tempdir().unwrap();
    let script = script_dir.path().join("permission-agent.sh");
    std::fs::write(
        &script,
        r#"#!/bin/sh
cat >/dev/null
printf 'operation not permitted\nOperation not permitted\n'
printf 'Permission denied\n' >&2
printf 'sandbox-exec: (deny file-write*)\n(deny network*)\n'
printf 'sandbox-'
sleep 0.05
printf 'exec: (deny'
sleep 0.05
printf ' network*)\n'
(printf 'tamper' >> .git) 2>/dev/null || true
printf 'impl\n' > made.txt
"#,
    )
    .unwrap();
    let command = format!(
        "sh {}",
        factory::executor::shell_quote(&script.to_string_lossy())
    );
    let config = build_config(1, &["test -f made.txt"], 10, None, "", &command);
    let case = setup_with_config(&config, &[]).await;
    let task = submit(&case, "Permission output", "# Spec\nPermission words.\n").await;
    let executor: Arc<dyn Executor> = Arc::new(command_executor(case._tmp.path()));
    let done = drive(&case, executor).await;

    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(done.failure_stage, None);
    assert_eq!(validation_verdict(&done).as_deref(), Some("PASS"));
    let report: serde_json::Value =
        serde_json::from_str(done.validation_json.as_deref().unwrap()).unwrap();
    assert_eq!(report["results"][0]["command"], "test -f made.txt");
    assert_eq!(report["results"][0]["verdict"], "PASS");

    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert!(!attempts[0].permission_denied);
    assert_eq!(attempts[0].exit_code, Some(0));
    assert_eq!(attempts[0].validation_verdict.as_deref(), Some("PASS"));

    let events = case.store.task_events(&task.id).await.unwrap();
    let finished = events
        .iter()
        .find(|e| e.kind == "executor_finished")
        .unwrap();
    assert!(
        !finished.detail.as_deref().unwrap_or("").contains("permission_denied"),
        "completion event must not report output-derived permission violations: {finished:?}"
    );

    let logs = case
        .store
        .query_task_logs(&task.id, &LogQuery::default())
        .await
        .unwrap();
    let output: String = logs
        .iter()
        .filter(|e| e.kind == LogKind::GenericOutput)
        .filter_map(|e| e.payload.get("text").and_then(|v| v.as_str()))
        .collect();
    for phrase in [
        "operation not permitted",
        "Operation not permitted",
        "Permission denied",
        "sandbox-exec: (deny file-write*)",
        "(deny network*)",
    ] {
        assert!(output.contains(phrase), "log lost {phrase:?}: {output}");
    }
    assert!(logs.iter().any(|e| {
        e.kind == LogKind::TaskFinished
            && e.payload["outcome"] == "SUCCEEDED"
            && e.payload.get("failure_stage").is_none()
    }));
}

#[tokio::test]
async fn failed_execution_with_permission_output_keeps_execution_failure_handling() {
    let script_dir = tempfile::tempdir().unwrap();
    let script = script_dir.path().join("failing-agent.sh");
    std::fs::write(
        &script,
        r#"#!/bin/sh
cat >/dev/null
printf 'Operation not permitted\nPermission denied\n(deny file-write*)\nsandbox-exec: failed\n'
printf 'partial\n' > partial.txt
exit 7
"#,
    )
    .unwrap();
    let command = format!(
        "sh {}",
        factory::executor::shell_quote(&script.to_string_lossy())
    );
    let config = build_config(
        1,
        &["printf validated > validation-marker.txt"],
        10,
        None,
        "",
        &command,
    );
    let case = setup_with_config(&config, &[]).await;
    let task = submit(&case, "Failing permission output", "# Spec\nFail.\n").await;
    let executor: Arc<dyn Executor> = Arc::new(command_executor(case._tmp.path()));
    let done = drive(&case, executor).await;

    assert_eq!(done.outcome.as_deref(), Some("ERROR"));
    assert_eq!(done.failure_stage, Some(Stage::Execution));
    assert!(done
        .failure_detail
        .as_deref()
        .unwrap()
        .contains("executor exited with code Some(7)"));
    assert!(done.validation_json.is_none());
    let worktree = worktree_of(&done);
    assert!(worktree.join("partial.txt").exists());
    assert!(
        !worktree.join("validation-marker.txt").exists(),
        "validation must not run after failed execution"
    );
    let attempts = case.store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].exit_code, Some(7));
    assert!(!attempts[0].permission_denied);
    assert_eq!(attempts[0].validation_verdict, None);
    let logs = case
        .store
        .query_task_logs(&task.id, &LogQuery::default())
        .await
        .unwrap();
    let output: String = logs
        .iter()
        .filter(|e| e.kind == LogKind::GenericOutput)
        .filter_map(|e| e.payload.get("text").and_then(|v| v.as_str()))
        .collect();
    assert!(output.contains("Operation not permitted"), "{output}");
    assert!(output.contains("(deny file-write*)"), "{output}");
}

#[cfg(unix)]
fn controller_process_alive(pid: i32) -> bool {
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
async fn wait_for_controller_pid_file(path: &Path) -> i32 {
    let started = std::time::Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(pid) = text.trim().parse::<i32>() {
                return pid;
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "pid file {} was not written",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn worker_shutdown_terminates_surviving_validation_descendants() {
    let tmp = tempfile::tempdir().unwrap();
    let leader_pid_path = tmp.path().join("leader.pid");
    let child_pid_path = tmp.path().join("child.pid");
    let script = format!(
        "echo $$ > {}; (trap '' TERM; sleep 30) & echo $! > {}; exit 0",
        factory::executor::shell_quote(&leader_pid_path.to_string_lossy()),
        factory::executor::shell_quote(&child_pid_path.to_string_lossy()),
    );
    let case = setup(1, &[&script], "").await;
    let _task = submit(&case, "WorkerCancel", "# Spec\nWorker cancel.\n").await;
    let executor = ScriptedExecutor::new(|req| {
        std::fs::write(req.worktree.join("done.txt"), "done").unwrap();
        Ok(ok(None))
    });
    let orchestrator = Orchestrator::new(case.store.clone(), Git::new(), executor);
    let mut worker = Worker::new(orchestrator);
    worker.poll_interval = Duration::from_millis(20);
    let (shutdown_tx, shutdown_rx) = tokio::sync::broadcast::channel::<()>(1);
    let worker_handle = tokio::spawn(async move { worker.run(shutdown_rx).await });

    let leader_pid = wait_for_controller_pid_file(&leader_pid_path).await;
    let child_pid = wait_for_controller_pid_file(&child_pid_path).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while controller_process_alive(leader_pid) {
        assert!(
            std::time::Instant::now() < deadline,
            "validation leader {leader_pid} did not exit"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        controller_process_alive(child_pid),
        "validation descendant {child_pid} exited before cancellation"
    );

    shutdown_tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), worker_handle)
        .await
        .expect("worker did not stop after shutdown")
        .expect("worker task panicked");
    result.expect("worker returned an error");

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while controller_process_alive(child_pid) {
        assert!(
            std::time::Instant::now() < deadline,
            "validation descendant {child_pid} survived worker cancellation"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn worker_runs_up_to_limit_concurrently() {
    let case = setup(1, &[], "").await;
    let mut tasks = Vec::new();
    for i in 1..=5 {
        tasks.push(submit(&case, &format!("C{i}"), "# Spec\nWork.\n").await);
    }
    let executor = ProbeExecutor::new(|_| true, succeed);
    let (tx, handle) = spawn_probe_worker(&case, executor.clone(), 3);

    executor.wait_for_calls(3).await;
    for t in &tasks[..3] {
        wait_for_state(&case.store, &t.id, TaskState::Running).await;
    }
    for t in &tasks[3..] {
        assert_eq!(case.store.get_task(&t.id).await.unwrap().unwrap().state, TaskState::Queued);
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(executor.calls().len(), 3, "limit exceeded");

    executor.release_all();
    for t in &tasks {
        wait_for_state(&case.store, &t.id, TaskState::Terminal).await;
    }
    assert_eq!(executor.calls().len(), 5, "duplicate or missing execution");
    assert_eq!(executor.peak.load(Ordering::SeqCst), 3);
    // Same-project concurrency must isolate workspaces: distinct worktree
    // and session directory per task.
    let mut worktrees = std::collections::HashSet::new();
    let mut session_dirs = std::collections::HashSet::new();
    for (id, worktree, session_dir) in executor.calls_detail() {
        assert!(worktrees.insert(worktree), "task {id} shared a worktree");
        assert!(session_dirs.insert(session_dir), "task {id} shared a session directory");
    }
    tx.send(()).unwrap();
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn worker_limit_one_is_sequential() {
    let case = setup(1, &[], "").await;
    let first = submit(&case, "S1", "# Spec\nWork.\n").await;
    let second = submit(&case, "S2", "# Spec\nWork.\n").await;
    let executor = ProbeExecutor::new(|_| true, succeed);
    let (tx, handle) = spawn_probe_worker(&case, executor.clone(), 1);

    executor.wait_for_calls(1).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(executor.calls(), vec![first.id.clone()], "limit 1 started two tasks");
    assert_eq!(case.store.get_task(&second.id).await.unwrap().unwrap().state, TaskState::Queued);

    executor.release_all();
    wait_for_state(&case.store, &second.id, TaskState::Terminal).await;
    assert_eq!(executor.calls(), vec![first.id.clone(), second.id.clone()]);
    assert_eq!(executor.peak.load(Ordering::SeqCst), 1);
    tx.send(()).unwrap();
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn worker_failure_releases_slot_without_interrupting_siblings() {
    let case = setup(1, &[], "").await;
    let failing = submit(&case, "F1", "# Spec\nWork.\n").await;
    let held = submit(&case, "F2", "# Spec\nWork.\n").await;
    let held_id = held.id.clone();
    let failing_id = failing.id.clone();
    let executor = ProbeExecutor::new(
        move |req| req.task_id == held_id,
        move |req| {
            if req.task_id == failing_id {
                return Ok(ExecutionOutcome {
                    success: false,
                    timed_out: false,
                    exit_code: Some(1),
                    output: "fail".to_string(),
                    session_id: None,
                });
            }
            succeed(req)
        },
    );
    let (tx, handle) = spawn_probe_worker(&case, executor.clone(), 2);

    wait_for_state(&case.store, &failing.id, TaskState::Terminal).await;
    let failed = case.store.get_task(&failing.id).await.unwrap().unwrap();
    assert_eq!(display_state(&failed), "failed");

    // The failed task's slot must take the next queued task while the
    // sibling is still executing.
    let next = submit(&case, "F3", "# Spec\nWork.\n").await;
    executor.wait_for_calls(3).await;
    assert!(executor.calls().contains(&next.id), "released slot stayed unused");
    assert_eq!(case.store.get_task(&held.id).await.unwrap().unwrap().state, TaskState::Running);

    executor.release_all();
    wait_for_state(&case.store, &next.id, TaskState::Terminal).await;
    tx.send(()).unwrap();
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn worker_limit_is_shared_across_projects() {
    let case = setup(1, &[], "").await;
    let repo_b = case._tmp.path().join("repo-b");
    std::fs::create_dir_all(&repo_b).unwrap();
    git(&repo_b, &["init", "-q", "-b", "main"]);
    git(&repo_b, &["config", "user.email", "test@example.com"]);
    git(&repo_b, &["config", "user.name", "Test"]);
    std::fs::write(repo_b.join("README.md"), "base\n").unwrap();
    git(&repo_b, &["add", "-A"]);
    git(&repo_b, &["commit", "-qm", "base"]);
    std::fs::create_dir_all(repo_b.join(".factory")).unwrap();
    std::fs::write(
        repo_b.join(".factory/config.toml"),
        build_config(1, &[], 10, None, "", "unused-agent").replace("{NAME}", "ctrl-shared-b"),
    )
    .unwrap();
    let (parsed_b, _) = Projects::new(&case.store).init(&repo_b).await.unwrap();
    let project_b = slug::slugify(&parsed_b.project.name);

    let a1 = submit(&case, "SharedA1", "# Spec\nWork.\n").await;
    let b1 = Projects::new(&case.store)
        .submit(&project_b, "SharedB1", "# Spec\nWork.\n")
        .await
        .unwrap();
    let a2 = submit(&case, "SharedA2", "# Spec\nWork.\n").await;

    let executor = ProbeExecutor::new(|_| true, succeed);
    let (tx, handle) = spawn_probe_worker(&case, executor.clone(), 2);
    executor.wait_for_calls(2).await;
    let calls = executor.calls();
    assert_eq!(calls.len(), 2);
    assert!(
        calls.contains(&a1.id) && calls.contains(&b1.id),
        "slots must fill FIFO across projects: {calls:?}"
    );
    assert_eq!(case.store.get_task(&a2.id).await.unwrap().unwrap().state, TaskState::Queued);
    executor.release_all();
    wait_for_state(&case.store, &a2.id, TaskState::Terminal).await;
    assert_eq!(executor.calls().len(), 3);
    assert_eq!(executor.peak.load(Ordering::SeqCst), 2);
    tx.send(()).unwrap();
    handle.await.unwrap().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn worker_shutdown_terminates_all_active_executor_groups() {
    let command = "printf 'work\\n' > work.txt; sleep 25".to_string();
    let config = build_config(1, &[], 10, None, "", &command);
    let case = setup_with_config(&config, &[]).await;
    let first = submit(&case, "Shut1", "# Spec\nWork.\n").await;
    let second = submit(&case, "Shut2", "# Spec\nWork.\n").await;
    let third = submit(&case, "Shut3", "# Spec\nWork.\n").await;

    let orchestrator =
        Orchestrator::new(case.store.clone(), Git::new(), Arc::new(CommandExecutor::new()));
    let mut worker = Worker::new(orchestrator);
    worker.poll_interval = Duration::from_millis(20);
    worker.max_concurrent_tasks = 2;
    let (tx, rx) = tokio::sync::broadcast::channel::<()>(1);
    let handle = tokio::spawn(async move { worker.run(rx).await });

    let pid_paths = [
        factory::paths::task_pid_path(&first.id).unwrap(),
        factory::paths::task_pid_path(&second.id).unwrap(),
    ];
    let mut pids = Vec::new();
    for path in &pid_paths {
        pids.push(wait_for_controller_pid_file(path).await);
    }
    assert!(pids[0] != pids[1], "concurrent tasks must own separate process groups");
    assert_eq!(case.store.get_task(&third.id).await.unwrap().unwrap().state, TaskState::Queued);

    tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("worker did not stop after shutdown")
        .expect("worker task panicked");
    result.expect("worker returned an error");

    for (id, path) in [&first.id, &second.id].iter().zip(&pid_paths) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::path::Path::new(path).exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "pid file for {id} survived shutdown"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    for pid in &pids {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while controller_process_alive(*pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "executor group {pid} survived worker shutdown"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    assert_eq!(case.store.get_task(&third.id).await.unwrap().unwrap().state, TaskState::Queued);

    // Interrupted recovery applies per affected task on the next start.
    let interrupted = case.store.reconcile_interrupted().await.unwrap();
    assert_eq!(interrupted.len(), 2);
    for id in [&first.id, &second.id] {
        let task = case.store.get_task(id).await.unwrap().unwrap();
        assert_eq!(display_state(&task), "failed");
        assert_eq!(task.outcome.as_deref(), Some("interrupted"));
    }
}

#[tokio::test]
async fn worker_shutdown_during_claim_leaves_no_spawned_pipeline() {
    let case = setup(1, &[], "").await;
    let first = submit(&case, "R6a", "# Spec\nWork.\n").await;
    let second = submit(&case, "R6b", "# Spec\nWork.\n").await;
    let executor = ProbeExecutor::new(|_| true, succeed);
    let (tx, handle) = spawn_probe_worker(&case, executor.clone(), 1);
    executor.wait_for_calls(1).await;

    // Free the only slot; the claim for the second task then sleeps 200 ms.
    // Shutdown arrives inside that window, so the claim commits but no
    // pipeline spawns: the row stays running and the next start reconciles
    // it as interrupted instead of stranding it.
    case.store.slow_next_claims(1);
    executor.release_all();
    wait_for_state(&case.store, &first.id, TaskState::Terminal).await;
    // Yield so the worker starts the delayed claim for the second task;
    // the shutdown signal then arrives while that claim is in flight.
    tokio::time::sleep(Duration::from_millis(100)).await;
    tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("worker did not stop after shutdown")
        .expect("worker task panicked");
    result.expect("worker returned an error");

    assert_eq!(executor.calls(), vec![first.id.clone()], "claimed-during-shutdown task ran");
    assert_eq!(case.store.get_task(&second.id).await.unwrap().unwrap().state, TaskState::Running);

    let interrupted = case.store.reconcile_interrupted().await.unwrap();
    assert_eq!(interrupted.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec![second.id.as_str()]);
    let recovered = case.store.get_task(&second.id).await.unwrap().unwrap();
    assert_eq!(display_state(&recovered), "failed");
    assert_eq!(recovered.outcome.as_deref(), Some("interrupted"));
}

#[tokio::test]
async fn worker_shutdown_before_claim_leaves_tasks_queued() {
    let case = setup(1, &[], "").await;
    let first = submit(&case, "R6c", "# Spec\nWork.\n").await;
    let second = submit(&case, "R6d", "# Spec\nWork.\n").await;
    let executor = ProbeExecutor::new(|_| true, succeed);
    let (tx, handle) = spawn_probe_worker(&case, executor.clone(), 1);
    executor.wait_for_calls(1).await;

    // No claim in flight: shutdown aborts the active pipeline (row stays
    // running for the next start) and leaves the queued task untouched.
    tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("worker did not stop after shutdown")
        .expect("worker task panicked");
    result.expect("worker returned an error");

    assert_eq!(executor.calls(), vec![first.id.clone()]);
    assert_eq!(case.store.get_task(&first.id).await.unwrap().unwrap().state, TaskState::Running);
    assert_eq!(case.store.get_task(&second.id).await.unwrap().unwrap().state, TaskState::Queued);
    let interrupted = case.store.reconcile_interrupted().await.unwrap();
    assert_eq!(interrupted.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec![first.id.as_str()]);
}

/// A24/R6: shutdown while several slots are still free. Both claims sleep
/// 200 ms; the signal is sent after the first claim commits, so it arrives
/// while the second claim is in flight and two slots are still free. The
/// in-flight claim commits but starts no pipeline, and no third claim is
/// attempted.
#[tokio::test]
async fn worker_shutdown_during_slot_filling_stops_further_claims() {
    let case = setup(1, &[], "").await;
    let first = submit(&case, "A24a", "# Spec\nWork.\n").await;
    let second = submit(&case, "A24b", "# Spec\nWork.\n").await;
    let third = submit(&case, "A24c", "# Spec\nWork.\n").await;
    let executor = ProbeExecutor::new(|_| true, succeed);

    case.store.slow_next_claims(2);
    let (tx, handle) = spawn_probe_worker(&case, executor.clone(), 3);
    wait_for_state(&case.store, &first.id, TaskState::Running).await;
    // The first claim committed ~200 ms ago; the second claim is inside its
    // 200 ms sleep, so the signal arrives mid-fill with free slots left.
    tokio::time::sleep(Duration::from_millis(50)).await;
    tx.send(()).unwrap();

    let result = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("worker did not stop after shutdown")
        .expect("worker task panicked");
    result.expect("worker returned an error");

    // The task claimed inside the shutdown window never started a pipeline
    // (at most the pre-shutdown task reached the executor), and the third
    // was never claimed at all.
    assert!(
        executor.calls().len() <= 1,
        "slot filling started a pipeline after shutdown: {:?}",
        executor.calls()
    );
    assert_eq!(
        case.store.get_task(&second.id).await.unwrap().unwrap().state,
        TaskState::Running
    );
    assert_eq!(
        case.store.get_task(&third.id).await.unwrap().unwrap().state,
        TaskState::Queued
    );

    let interrupted = case.store.reconcile_interrupted().await.unwrap();
    assert_eq!(
        interrupted.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        vec![first.id.as_str(), second.id.as_str()]
    );
    for id in [&first.id, &second.id] {
        let task = case.store.get_task(id).await.unwrap().unwrap();
        assert_eq!(display_state(&task), "failed");
        assert_eq!(task.outcome.as_deref(), Some("interrupted"));
    }
    assert_eq!(
        case.store.get_task(&third.id).await.unwrap().unwrap().state,
        TaskState::Queued,
        "unclaimed task must survive reconciliation"
    );
}

#[tokio::test]
async fn worker_executor_panic_isolated_from_siblings() {
    let case = setup(1, &[], "").await;
    let panicking = submit(&case, "P1", "# Spec\nWork.\n").await;
    let sibling = submit(&case, "P2", "# Spec\nWork.\n").await;
    let panicking_id = panicking.id.clone();
    let hold_id = panicking.id.clone();
    let executor = ProbeExecutor::new(
        move |req| req.task_id != hold_id,
        move |req| {
            if req.task_id == panicking_id {
                panic!("executor exploded for {}", req.task_id);
            }
            succeed(req)
        },
    );
    let (tx, handle) = spawn_probe_worker(&case, executor.clone(), 2);

    wait_for_state(&case.store, &panicking.id, TaskState::Terminal).await;
    let dead = case.store.get_task(&panicking.id).await.unwrap().unwrap();
    assert_eq!(display_state(&dead), "failed");
    assert_eq!(dead.outcome.as_deref(), Some("ERROR"));
    assert_eq!(dead.failure_stage, Some(Stage::Execution));
    assert!(
        dead.failure_detail.as_deref().is_some_and(|d| d.contains("pipeline panicked")),
        "panic detail missing: {:?}",
        dead.failure_detail
    );
    assert!(!handle.is_finished(), "worker loop died with the panicked pipeline");

    // The panicked slot is refilled with the next queued task while the
    // sibling keeps executing.
    let next = submit(&case, "P3", "# Spec\nWork.\n").await;
    executor.wait_for_calls(3).await;
    assert!(executor.calls().contains(&next.id), "panicked slot stayed unused");
    assert_eq!(case.store.get_task(&sibling.id).await.unwrap().unwrap().state, TaskState::Running);

    executor.release_all();
    wait_for_state(&case.store, &next.id, TaskState::Terminal).await;
    tx.send(()).unwrap();
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn worker_transient_claim_failure_keeps_loop_and_siblings() {
    let case = setup(1, &[], "").await;
    let held = submit(&case, "C1", "# Spec\nWork.\n").await;
    let held_id = held.id.clone();
    let executor = ProbeExecutor::new(move |req| req.task_id == held_id, succeed);
    let (tx, handle) = spawn_probe_worker(&case, executor.clone(), 2);
    executor.wait_for_calls(1).await;

    case.store.fail_next_claims(2);
    let next = submit(&case, "C2", "# Spec\nWork.\n").await;
    executor.wait_for_calls(2).await;
    assert!(!handle.is_finished(), "worker loop died on a transient claim error");
    assert_eq!(executor.calls(), vec![held.id.clone(), next.id.clone()], "queue order changed");
    assert_eq!(case.store.get_task(&held.id).await.unwrap().unwrap().state, TaskState::Running);

    executor.release_all();
    wait_for_state(&case.store, &next.id, TaskState::Terminal).await;
    assert_eq!(executor.calls().len(), 2, "duplicate execution after retry");
    tx.send(()).unwrap();
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn worker_validation_occupies_slot_until_finished() {
    let config = build_config(1, &["sleep 0.4"], 10, None, "", "printf 'work\\n' > work.txt");
    let case = setup_with_config(&config, &[]).await;
    let first = submit(&case, "V1", "# Spec\nWork.\n").await;
    let second = submit(&case, "V2", "# Spec\nWork.\n").await;
    let executor = ProbeExecutor::new(|_| false, succeed);
    let (tx, handle) = spawn_probe_worker(&case, executor.clone(), 1);

    executor.wait_for_calls(1).await;
    // The validation command runs to completion inside the same slot: the
    // second task must not start while the first is validating.
    let started = std::time::Instant::now();
    loop {
        let task = case.store.get_task(&first.id).await.unwrap().unwrap();
        if task.state == TaskState::Validating {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "first task never reached validating: {:?}",
            task.state
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(case.store.get_task(&second.id).await.unwrap().unwrap().state, TaskState::Queued);
    assert_eq!(executor.calls(), vec![first.id.clone()]);

    wait_for_state(&case.store, &second.id, TaskState::Terminal).await;
    assert_eq!(executor.calls().len(), 2);
    tx.send(()).unwrap();
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn worker_concurrent_repairs_keep_session_and_feedback_isolated() {
    let config = build_config(
        2,
        &["test -f fixed.txt"],
        10,
        None,
        "mode = \"persistent\"\nstart_args = \"--start\"\nresume_args = \"--resume\"",
        "unused-agent",
    );
    let case = setup_with_config(&config, &[]).await;
    let first = submit(&case, "R13a", "# Spec\nFirst requirements.\n").await;
    let second = submit(&case, "R13b", "# Spec\nSecond requirements.\n").await;
    let first_id = first.id.clone();
    let executor = ScriptedExecutor::new(move |req| {
        if req.attempt == 1 {
            assert_eq!(req.session.session_id, None, "first attempt must start a session");
            std::fs::write(req.worktree.join(format!("{}.v1.txt", req.task_id)), "v1").unwrap();
            return Ok(ok(Some(format!("session-{}", req.task_id))));
        }
        // Repair resumes this task's own session with this task's feedback.
        assert_eq!(
            req.session.session_id.as_deref(),
            Some(format!("session-{}", req.task_id).as_str())
        );
        let own = if req.task_id == first_id { "First" } else { "Second" };
        assert!(req.specification.contains(own), "repair feedback crossed tasks");
        assert!(
            req.specification.contains("test -f fixed.txt"),
            "repair lost validation feedback"
        );
        std::fs::write(req.worktree.join("fixed.txt"), "ok").unwrap();
        Ok(ok(Some(format!("session-{}", req.task_id))))
    });
    let orchestrator = Orchestrator::new(case.store.clone(), Git::new(), executor.clone());
    let mut worker = Worker::new(orchestrator);
    worker.poll_interval = Duration::from_millis(20);
    worker.max_concurrent_tasks = 2;
    let (tx, rx) = tokio::sync::broadcast::channel::<()>(1);
    let handle = tokio::spawn(async move { worker.run(rx).await });

    wait_for_state(&case.store, &first.id, TaskState::Terminal).await;
    wait_for_state(&case.store, &second.id, TaskState::Terminal).await;
    for t in [&first, &second] {
        let done = case.store.get_task(&t.id).await.unwrap().unwrap();
        assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
        assert_eq!(done.attempts_used, 2);
        assert_eq!(done.session_id.as_deref(), Some(format!("session-{}", t.id).as_str()));
        // Every attempt of this task recorded its own conversation id.
        let attempts = case.store.task_attempts(&t.id).await.unwrap();
        assert_eq!(attempts.len(), 2);
        for a in &attempts {
            assert_eq!(
                a.session_id.as_deref(),
                Some(format!("session-{}", t.id).as_str()),
                "attempt {} of {} lost its own session",
                a.attempt_number,
                t.id
            );
        }
    }
    let calls = executor.calls();
    assert_eq!(calls.len(), 4);
    // First attempts open a session (nothing to resume yet); each repair
    // resumes exactly its own task's conversation.
    for call in &calls {
        let expected = if call.attempt == 1 {
            None
        } else {
            Some(format!("session-{}", call.task_id))
        };
        assert_eq!(
            call.session_id.as_deref(),
            expected.as_deref(),
            "unexpected session on {} attempt {}: {:?}",
            call.task_id,
            call.attempt,
            call.session_id
        );
    }
    let session_dirs: std::collections::HashSet<PathBuf> =
        calls.iter().map(|c| c.session_dir.clone()).collect();
    assert_eq!(session_dirs.len(), 2, "concurrent repairs shared a session directory");
    tx.send(()).unwrap();
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn worker_stateless_repairs_keep_requirements_isolated() {
    let config = build_config(2, &["test -f fixed.txt"], 10, None, "mode = \"stateless\"", "unused-agent");
    let case = setup_with_config(&config, &[]).await;
    let first = submit(&case, "R13c", "# Spec\nAlpha requirements.\n").await;
    let second = submit(&case, "R13d", "# Spec\nBeta requirements.\n").await;
    let executor = ScriptedExecutor::new(|req| {
        assert_eq!(req.session.session_id, None, "stateless repairs must not carry a session");
        if req.attempt == 1 {
            std::fs::write(req.worktree.join(format!("{}.v1.txt", req.task_id)), "v1").unwrap();
        } else {
            let own = if req.task_id == "TASK-001" { "Alpha" } else { "Beta" };
            let other = if req.task_id == "TASK-001" { "Beta" } else { "Alpha" };
            assert!(req.specification.contains(own), "requirements crossed tasks");
            assert!(!req.specification.contains(other), "foreign requirements leaked");
            std::fs::write(req.worktree.join("fixed.txt"), "ok").unwrap();
        }
        Ok(ok(None))
    });
    let orchestrator = Orchestrator::new(case.store.clone(), Git::new(), executor.clone());
    let mut worker = Worker::new(orchestrator);
    worker.poll_interval = Duration::from_millis(20);
    worker.max_concurrent_tasks = 2;
    let (tx, rx) = tokio::sync::broadcast::channel::<()>(1);
    let handle = tokio::spawn(async move { worker.run(rx).await });

    wait_for_state(&case.store, &first.id, TaskState::Terminal).await;
    wait_for_state(&case.store, &second.id, TaskState::Terminal).await;
    assert_eq!(executor.calls().len(), 4);
    tx.send(()).unwrap();
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn worker_simultaneous_completions_refill_once_each_fifo() {
    let case = setup(1, &[], "").await;
    let mut first_wave = Vec::new();
    for i in 1..=2 {
        first_wave.push(submit(&case, &format!("Q{i}"), "# Spec\nWork.\n").await);
    }
    let executor = ProbeExecutor::new(|_| true, succeed);
    let (tx, handle) = spawn_probe_worker(&case, executor.clone(), 2);
    executor.wait_for_calls(2).await;
    for t in &first_wave {
        wait_for_state(&case.store, &t.id, TaskState::Running).await;
    }
    let third = submit(&case, "Q3", "# Spec\nWork.\n").await;
    let fourth = submit(&case, "Q4", "# Spec\nWork.\n").await;

    // Both slots free at the same instant (single release wakes both).
    executor.release_all();
    wait_for_state(&case.store, &third.id, TaskState::Terminal).await;
    wait_for_state(&case.store, &fourth.id, TaskState::Terminal).await;
    let calls = executor.calls();
    assert_eq!(calls.len(), 4, "duplicate or missing execution");
    let unique: std::collections::HashSet<&String> = calls.iter().collect();
    assert_eq!(unique.len(), 4, "task executed twice: {calls:?}");
    let claim_order: Vec<String> = sqlx::query_scalar(
        "SELECT task_id FROM task_events WHERE kind = 'claimed' ORDER BY id",
    )
    .fetch_all(case.store.pool())
    .await
    .unwrap();
    assert_eq!(
        claim_order,
        vec![
            first_wave[0].id.clone(),
            first_wave[1].id.clone(),
            third.id.clone(),
            fourth.id.clone(),
        ],
        "committed claims must follow FIFO submission order"
    );
    // (Second-wave calls are not blocked, so no peak-overlap claim here;
    // the guarantee is one execution per task and FIFO refill.)
    tx.send(()).unwrap();
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn worker_panic_and_claim_failure_recover_queue_order() {
    let case = setup(1, &[], "").await;
    let first = submit(&case, "Z1", "# Spec\nWork.\n").await;
    let panicking = submit(&case, "Z2", "# Spec\nWork.\n").await;
    let panicking_id = panicking.id.clone();
    let hold_id = panicking.id.clone();
    let executor = ProbeExecutor::new(
        move |req| req.task_id != hold_id,
        move |req| {
            if req.task_id == panicking_id {
                panic!("executor exploded");
            }
            succeed(req)
        },
    );
    let (tx, handle) = spawn_probe_worker(&case, executor.clone(), 2);
    executor.wait_for_calls(2).await;
    case.store.fail_next_claims(2);
    let last = submit(&case, "Z3", "# Spec\nWork.\n").await;
    executor.wait_for_calls(3).await;
    assert_eq!(executor.calls()[2], last.id, "queue resumed out of order");
    executor.release_all();
    wait_for_state(&case.store, &last.id, TaskState::Terminal).await;
    wait_for_state(&case.store, &first.id, TaskState::Terminal).await;
    let dead = case.store.get_task(&panicking.id).await.unwrap().unwrap();
    assert_eq!(display_state(&dead), "failed");
    tx.send(()).unwrap();
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn worker_lagged_shutdown_signal_does_not_claim_or_launch() {
    let case = setup(1, &[], "").await;
    let task = submit(&case, "Lagged", "# Spec\nWork.\n").await;
    let executor = ProbeExecutor::new(|_| true, succeed);
    let orchestrator = Orchestrator::new(case.store.clone(), Git::new(), executor.clone());
    let mut worker = Worker::new(orchestrator);
    worker.poll_interval = Duration::from_millis(20);
    worker.max_concurrent_tasks = 1;
    let (tx, rx) = tokio::sync::broadcast::channel::<()>(1);
    // Two signals before consumption on a capacity-one channel: the receiver
    // observes Lagged rather than Empty (R1/A2).
    tx.send(()).unwrap();
    tx.send(()).unwrap();
    let handle = tokio::spawn(async move { worker.run(rx).await });
    let result = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("worker did not stop after lagged shutdown")
        .expect("worker task panicked");
    result.expect("worker returned an error");
    assert!(executor.calls().is_empty(), "lagged shutdown started work: {:?}", executor.calls());
    assert_eq!(case.store.get_task(&task.id).await.unwrap().unwrap().state, TaskState::Queued);
}

#[tokio::test]
async fn worker_panic_payload_secret_is_not_exposed() {
    let case = setup(1, &[], "").await;
    let secret = "SYNTHETIC-PANIC-SECRET-7f3a9c";
    let machine_path = case._tmp.path().join("absent-machine.toml");
    std::fs::write(
        &machine_path,
        "[notifications.telegram]\nenabled = true\nchat_id = \"123\"\n",
    )
    .unwrap();
    let task = submit(&case, "SecretPanic", "# Spec\nPanic.\n").await;
    let panicking_id = task.id.clone();
    let secret_owned = secret.to_string();
    let executor = ScriptedExecutor::new(move |req| {
        if req.task_id == panicking_id {
            panic!("sensitive panic payload {secret_owned}");
        }
        succeed(req)
    });
    let orchestrator = Orchestrator::new(case.store.clone(), Git::new(), executor);
    let mut worker = Worker::new(orchestrator);
    worker.poll_interval = Duration::from_millis(20);
    let (tx, rx) = tokio::sync::broadcast::channel::<()>(1);
    let handle = tokio::spawn(async move { worker.run(rx).await });
    wait_for_state(&case.store, &task.id, TaskState::Terminal).await;
    let dead = case.store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(dead.outcome.as_deref(), Some("ERROR"));
    assert_eq!(dead.failure_stage, Some(Stage::Execution));
    let detail = dead.failure_detail.as_deref().unwrap_or("");
    assert!(detail.contains("pipeline panicked"), "{detail}");
    assert!(!detail.contains(secret), "panic payload leaked: {detail}");
    for event in case.store.task_events(&task.id).await.unwrap() {
        assert!(
            !event.detail.as_deref().unwrap_or("").contains(secret),
            "panic payload leaked into task event: {event:?}"
        );
    }
    for attempt in case.store.task_attempts(&task.id).await.unwrap() {
        assert!(!attempt.error_detail.as_deref().unwrap_or("").contains(secret));
        assert!(!attempt.output_tail.as_deref().unwrap_or("").contains(secret));
    }
    let notes = case.store.list_notifications().await.unwrap();
    assert!(notes.iter().any(|n| n.task_id == task.id && n.event == "failed"));
    for note in &notes {
        assert!(!note.message.contains(secret), "panic payload leaked into notification: {}", note.message);
    }
    assert!(!handle.is_finished());
    tx.send(()).unwrap();
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn paused_resumed_task_is_not_finalized_by_previous_pipeline() {
    let case = setup(1, &[], "").await;
    let task = submit(&case, "ResumeRace", "# Spec\nWork.\n").await;
    let gate = Arc::new(Gate {
        attempt: 1,
        armed: AtomicBool::new(true),
        started: Notify::new(),
        release: Notify::new(),
    });
    let executor = ScriptedExecutor::with_gate(
        move |req| {
            std::fs::write(req.worktree.join("stale.txt"), "stale\n").unwrap();
            Ok(ok(None))
        },
        gate.clone(),
    );
    let first = case.store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(first.id, task.id);
    let old_orch = Orchestrator::new(case.store.clone(), Git::new(), executor.clone());
    let old = tokio::spawn(async move { old_orch.run_task(first).await });
    gate.started.notified().await;
    lifecycle::pause(&case.store, &task.id).await.unwrap();
    lifecycle::resume(&case.store, &task.id).await.unwrap();
    gate.release.notify_one();
    old.await.unwrap().unwrap();
    let after = case.store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(after.state, TaskState::Queued);
    assert_eq!(after.outcome, None);
    assert_eq!(after.failure_detail, None);
    assert_eq!(after.attempts_used, 0);
}

#[tokio::test]
async fn stale_execution_failure_does_not_overwrite_newer_execution() {
    let case = setup(1, &[], "").await;
    let task = submit(&case, "StaleFailure", "# Spec\nWork.\n").await;
    let gate = Arc::new(Gate {
        attempt: 1,
        armed: AtomicBool::new(true),
        started: Notify::new(),
        release: Notify::new(),
    });
    let invocations = Arc::new(AtomicUsize::new(0));
    let calls = invocations.clone();
    let executor = ScriptedExecutor::with_gate(
        move |req| {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                std::fs::write(req.worktree.join(format!("{}.txt", req.task_id)), "new\n").unwrap();
                Ok(ok(None))
            } else {
                Ok(ExecutionOutcome {
                    success: false,
                    timed_out: false,
                    exit_code: Some(1),
                    output: "stale failure".to_string(),
                    session_id: None,
                })
            }
        },
        gate.clone(),
    );
    let first = case.store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(first.id, task.id);
    let first_generation = first.claim_generation;
    let old_orch = Orchestrator::new(case.store.clone(), Git::new(), executor.clone());
    let old = tokio::spawn(async move { old_orch.run_task(first).await });
    gate.started.notified().await;
    lifecycle::pause(&case.store, &task.id).await.unwrap();
    lifecycle::resume(&case.store, &task.id).await.unwrap();
    let second = case.store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(second.id, task.id);
    assert!(second.claim_generation > first_generation);
    let new_orch = Orchestrator::new(case.store.clone(), Git::new(), executor.clone());
    new_orch.run_task(second).await.unwrap();
    let done = case.store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    gate.release.notify_one();
    old.await.unwrap().unwrap();
    let after = case.store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(after.state, TaskState::Terminal);
    assert_eq!(after.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(after.failure_detail, None);
    assert_eq!(after.attempts_used, 1);
    let events = case.store.task_events(&task.id).await.unwrap();
    assert!(!events.iter().any(|e| e.kind == "result_failed"), "{events:?}");
    let notes = case.store.list_notifications().await.unwrap();
    assert!(
        !notes.iter().any(|n| n.task_id == task.id && n.event == "failed"),
        "stale failure generated a failure notification"
    );
}

#[tokio::test]
async fn worker_honors_bounded_claim_backoff_with_long_poll_interval() {
    let case = setup(1, &[], "").await;
    let task = submit(&case, "Backoff", "# Spec\nWork.\n").await;
    let executor = ProbeExecutor::new(|_| false, succeed);
    let orchestrator = Orchestrator::new(case.store.clone(), Git::new(), executor.clone());
    let mut worker = Worker::new(orchestrator);
    worker.poll_interval = Duration::from_secs(5);
    worker.max_concurrent_tasks = 1;
    case.store.fail_next_claims(3);
    let (tx, rx) = tokio::sync::broadcast::channel::<()>(1);
    let handle = tokio::spawn(async move { worker.run(rx).await });
    // 100 + 200 + 400 ms backoff must retry well before a 5 s poll wait.
    tokio::time::timeout(
        Duration::from_secs(4),
        wait_for_state(&case.store, &task.id, TaskState::Terminal),
    )
    .await
    .expect("claim backoff waited for the polling interval instead of retrying");
    assert_eq!(executor.calls(), vec![task.id.clone()]);
    tx.send(()).unwrap();
    handle.await.unwrap().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn worker_shutdown_terminates_factory_git_group_only() {
    use std::os::unix::fs::PermissionsExt;
    let case = setup(1, &[], "").await;
    let task = submit(&case, "GitShutdown", "# Spec\nWork.\n").await;
    let leader_path = case._tmp.path().join("git-leader.pid");
    let child_path = case._tmp.path().join("git-child.pid");
    let script_path = case._tmp.path().join("fake-git.sh");
    let script = format!(
        "#!/bin/sh\ncase \"$1\" in\n  rev-parse)\n    if [ \"$2\" = \"--verify\" ]; then exit 1; fi\n    if [ \"$2\" = \"--show-toplevel\" ]; then pwd; exit 0; fi\n    echo \"0123456789abcdef0123456789abcdef01234567\"; exit 0 ;;\n  branch)\n    echo $$ > {leader}\n    (trap '' TERM; sleep 30) & echo $! > {child}\n    wait\n    ;;\n  *) exit 0 ;;\nesac\n",
        leader = factory::executor::shell_quote(&leader_path.to_string_lossy()),
        child = factory::executor::shell_quote(&child_path.to_string_lossy()),
    );
    std::fs::write(&script_path, script).unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut unrelated = Command::new("git")
        .current_dir(&case.repo)
        .args(["cat-file", "--batch"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let unrelated_pid = unrelated.id() as i32;
    assert!(controller_process_alive(unrelated_pid));
    let executor = ScriptedExecutor::new(|req| {
        std::fs::write(req.worktree.join("work.txt"), "work\n").unwrap();
        Ok(ok(None))
    });
    let orchestrator = Orchestrator::new(
        case.store.clone(),
        Git::with_bin(script_path.to_string_lossy().to_string()),
        executor,
    );
    let mut worker = Worker::new(orchestrator);
    worker.poll_interval = Duration::from_millis(20);
    let (tx, rx) = tokio::sync::broadcast::channel::<()>(1);
    let handle = tokio::spawn(async move { worker.run(rx).await });
    let leader_pid = wait_for_controller_pid_file(&leader_path).await;
    let child_pid = wait_for_controller_pid_file(&child_path).await;
    tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("worker did not stop after git shutdown")
        .expect("worker task panicked");
    result.expect("worker returned an error");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while controller_process_alive(leader_pid) || controller_process_alive(child_pid) {
        assert!(
            std::time::Instant::now() < deadline,
            "factory-owned git process survived shutdown"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        controller_process_alive(unrelated_pid),
        "unrelated git process was terminated by worker shutdown"
    );
    let _ = unrelated.kill();
    let _ = unrelated.wait();
    let interrupted = case.store.reconcile_interrupted().await.unwrap();
    assert_eq!(
        interrupted.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        vec![task.id.as_str()]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn interrupted_workspace_mutation_is_recoverable_after_restart() {
    use std::os::unix::fs::PermissionsExt;
    let case = setup(1, &[], "").await;
    let task = submit(&case, "GitRecover", "# Spec\nWork.\n").await;
    let expected_ws =
        factory::orchestrator::TaskWorkspace::new(&case.project_id, &task.id, "GitRecover").unwrap();
    let expected_branch = expected_ws.branch.clone();
    let leader_path = case._tmp.path().join("git-recover-leader.pid");
    let child_path = case._tmp.path().join("git-recover-child.pid");
    let script_path = case._tmp.path().join("fake-git-recover.sh");
    let script = format!(
        "#!/bin/sh\ncase \"$1\" in\n  rev-parse)\n    if [ \"$2\" = \"--verify\" ]; then exit 1; fi\n    if [ \"$2\" = \"--show-toplevel\" ]; then pwd; exit 0; fi\n    git rev-parse \"$2\"; exit $? ;;\n  branch)\n    git branch \"$2\" \"$3\" || exit 1\n    echo $$ > {leader}\n    (sleep 30) & echo $! > {child}\n    wait\n    ;;\n  *) exit 0 ;;\nesac\n",
        leader = factory::executor::shell_quote(&leader_path.to_string_lossy()),
        child = factory::executor::shell_quote(&child_path.to_string_lossy()),
    );
    std::fs::write(&script_path, script).unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let executor = ScriptedExecutor::new(|req| {
        std::fs::write(req.worktree.join("work.txt"), "work\n").unwrap();
        Ok(ok(None))
    });
    let orchestrator = Orchestrator::new(
        case.store.clone(),
        Git::with_bin(script_path.to_string_lossy().to_string()),
        executor,
    );
    let mut worker = Worker::new(orchestrator);
    worker.poll_interval = Duration::from_millis(20);
    let (tx, rx) = tokio::sync::broadcast::channel::<()>(1);
    let handle = tokio::spawn(async move { worker.run(rx).await });
    let leader_pid = wait_for_controller_pid_file(&leader_path).await;
    let child_pid = wait_for_controller_pid_file(&child_path).await;
    tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("worker did not stop after interrupted mutation")
        .expect("worker task panicked");
    result.expect("worker returned an error");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while controller_process_alive(leader_pid) || controller_process_alive(child_pid) {
        assert!(std::time::Instant::now() < deadline, "git descendants survived shutdown");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The branch mutation already committed before interruption; the row has
    // no branch evidence yet, so recovery must detect the derived branch.
    let branch_ref = format!("refs/heads/{expected_branch}");
    git(&case.repo, &["rev-parse", "--verify", branch_ref.as_str()]);
    let interrupted = case.store.reconcile_interrupted().await.unwrap();
    assert_eq!(interrupted.len(), 1);
    let recovered = case.store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(recovered.outcome.as_deref(), Some("interrupted"));
    lifecycle::retry(&case.store, &task.id).await.unwrap();
    let executor = ScriptedExecutor::new(|req| {
        std::fs::write(req.worktree.join("work.txt"), "work\n").unwrap();
        Ok(ok(None))
    });
    let orchestrator = Orchestrator::new(case.store.clone(), Git::new(), executor);
    let mut worker = Worker::new(orchestrator);
    worker.poll_interval = Duration::from_millis(20);
    let (tx, rx) = tokio::sync::broadcast::channel::<()>(1);
    let handle = tokio::spawn(async move { worker.run(rx).await });
    wait_for_state(&case.store, &task.id, TaskState::Terminal).await;
    let done = case.store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    tx.send(()).unwrap();
    handle.await.unwrap().unwrap();
}
