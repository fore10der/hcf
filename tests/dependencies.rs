//! Integration coverage for follow-up dependency chains: persistence,
//! append/next insertion, automatic release, branch reuse with commit
//! ancestry, fresh agent context, recovery actions, branch-isolation
//! claiming and MCP input/output.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use async_trait::async_trait;
use factory::error::FactoryError;
use factory::executor::{ExecutionOutcome, ExecutionRequest, Executor};
use factory::git::Git;
use factory::lifecycle;
use factory::orchestrator::Orchestrator;
use factory::projects::Projects;
use factory::secrets::{CredentialStore, SecretError};
use factory::task::{Stage, TaskState};
use factory::storage::{display_state, Store, TaskRecord};

static FACTORY_HOME: LazyLock<PathBuf> = LazyLock::new(|| {
    let dir = std::env::temp_dir().join(format!("factory-dependencies-{}", std::process::id()));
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
    !Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
        .status
        .success()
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

async fn open_isolated_store(db_path: &Path, tmp: &Path) -> Store {
    Store::open(db_path)
        .await
        .unwrap()
        .with_machine_config_path(tmp.join("absent-machine.toml"))
        .with_credentials(Arc::new(NoCreds))
}

struct Case {
    _tmp: tempfile::TempDir,
    repo: PathBuf,
    db_path: PathBuf,
    store: Store,
    project_id: String,
}

async fn setup_repo() -> Case {
    touch_factory_home();
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), "base\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base"]);

    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let name = format!("deps-{}-{}", std::process::id(), id);
    let config = format!(
        r#"
[project]
name = {name:?}
base_branch = "main"

[executor]
command = "unused-agent"
timeout_seconds = 30
max_attempts = 1

[validation]
commands = []
timeout_seconds = 10

[permissions]
allow = ["file_write", "network", "subprocess"]
"#
    );
    let config_dir = repo.join(".factory");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("config.toml"), config).unwrap();

    let db_path = tmp.path().join("factory.db");
    let store = open_isolated_store(&db_path, tmp.path()).await;
    let projects = Projects::new(&store);
    let (parsed, created) = projects.init(&repo).await.unwrap();
    assert!(!created, "test wrote config before init");
    let project_id = slug::slugify(&parsed.project.name);
    Case {
        _tmp: tmp,
        repo,
        db_path,
        store,
        project_id,
    }
}

async fn register_project(store: &Store, project_id: &str) {
    store
        .register_project(project_id, &format!("/tmp/repo-{project_id}"), project_id, "main")
        .await
        .unwrap();
}

async fn submit(store: &Store, project_id: &str, title: &str) -> TaskRecord {
    Projects::new(store)
        .submit(project_id, title, &format!("# {title}\n"))
        .await
        .unwrap()
}

async fn follow_up(
    store: &Store,
    project_id: &str,
    title: &str,
    follow_up_to: &str,
    position: Option<&str>,
) -> TaskRecord {
    Projects::new(store)
        .submit_follow_up(
            project_id,
            title,
            &format!("# {title}\n"),
            follow_up_to,
            position,
        )
        .await
        .unwrap()
}

async fn complete(store: &Store, id: &str, commit: Option<&str>) {
    let task = store.get_task(id).await.unwrap().unwrap();
    let evidence = factory::storage::TaskEvidence {
        branch: task.branch.clone(),
        commit: commit.map(str::to_string),
        workspace_path: task.workspace_path.clone(),
        validation_json: None,
        executor_output_tail: None,
    };
    store
        .finish(
            id,
            TaskState::Completed,
            Some("SUCCEEDED"),
            None,
            Some(&evidence),
        )
        .await
        .unwrap();
}

async fn fail(store: &Store, id: &str, outcome: &str, detail: &str) {
    let task = store.get_task(id).await.unwrap().unwrap();
    let evidence = factory::storage::TaskEvidence {
        branch: task.branch.clone(),
        commit: task.commit.clone(),
        workspace_path: task.workspace_path.clone(),
        validation_json: None,
        executor_output_tail: None,
    };
    store
        .finish(
            id,
            TaskState::Failed,
            Some(outcome),
            Some((Stage::Validation, detail)),
            Some(&evidence),
        )
        .await
        .unwrap();
}

#[derive(Clone)]
struct Call {
    task_id: String,
    spec: String,
    worktree: PathBuf,
    session_id: Option<String>,
    session_dir: PathBuf,
}

type Hook = Arc<dyn Fn(&ExecutionRequest) -> factory::Result<()> + Send + Sync>;

#[derive(Clone)]
struct RecordingExecutor {
    calls: Arc<Mutex<Vec<Call>>>,
    hook: Hook,
}

impl RecordingExecutor {
    fn new(hook: impl Fn(&ExecutionRequest) -> factory::Result<()> + Send + Sync + 'static) -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            hook: Arc::new(hook),
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl Executor for RecordingExecutor {
    async fn execute(&self, req: ExecutionRequest) -> factory::Result<ExecutionOutcome> {
        self.calls.lock().unwrap().push(Call {
            task_id: req.task_id.clone(),
            spec: req.specification.clone(),
            worktree: req.worktree.clone(),
            session_id: req.session.session_id.clone(),
            session_dir: req.session.session_dir.clone(),
        });
        (self.hook)(&req)?;
        Ok(ExecutionOutcome {
            success: true,
            timed_out: false,
            exit_code: Some(0),
            output: "ok".to_string(),
            session_id: Some(format!("session-{}", req.task_id)),
        })
    }
}

async fn drive(store: &Store, executor: Arc<dyn Executor>) -> TaskRecord {
    let claimed = store.claim_next_task().await.unwrap().unwrap();
    let orchestrator = Orchestrator::new(store.clone(), Git::new(), executor);
    orchestrator.run_task(claimed.clone()).await.unwrap();
    store.get_task(&claimed.id).await.unwrap().unwrap()
}

#[tokio::test]
async fn follow_up_chain_persists_and_exposes_both_directions() {
    touch_factory_home();
    let tmp = tempfile::tempdir().unwrap();
    let store = open_isolated_store(&tmp.path().join("factory.db"), tmp.path()).await;
    register_project(&store, "p1").await;
    let projects = Projects::new(&store);

    let a = submit(&store, "p1", "A").await;
    assert_eq!(display_state(&a), "queued");
    let b = projects
        .submit_follow_up("p1", "B", "# B\n", &a.id, None)
        .await
        .unwrap();
    assert_eq!(b.state, TaskState::Blocked);
    assert_eq!(display_state(&b), "blocked");
    assert_eq!(b.depends_on.as_deref(), Some(a.id.as_str()));
    assert!(b.branch_inherited);
    assert_eq!(
        b.branch.as_deref(),
        Some(factory::task::task_branch_name(&a.id, "A").as_str())
    );
    let c = projects
        .submit_follow_up("p1", "C", "# C\n", &b.id, Some("append"))
        .await
        .unwrap();
    assert_eq!(c.depends_on.as_deref(), Some(b.id.as_str()));
    assert_eq!(c.state, TaskState::Blocked);
    let d = projects
        .submit_follow_up("p1", "D", "# D\n", &a.id, None)
        .await
        .unwrap();
    assert_eq!(d.depends_on.as_deref(), Some(c.id.as_str()));
    assert_eq!(d.state, TaskState::Blocked);

    let a_now = store.get_task(&a.id).await.unwrap().unwrap();
    assert_eq!(a_now.follow_ups, vec![b.id.clone()]);
    let b_now = store.get_task(&b.id).await.unwrap().unwrap();
    assert_eq!(b_now.depends_on.as_deref(), Some(a.id.as_str()));
    assert_eq!(b_now.follow_ups, vec![c.id.clone()]);
    let c_now = store.get_task(&c.id).await.unwrap().unwrap();
    assert_eq!(c_now.depends_on.as_deref(), Some(b.id.as_str()));
    assert_eq!(c_now.follow_ups, vec![d.id.clone()]);
    let d_now = store.get_task(&d.id).await.unwrap().unwrap();
    assert!(d_now.follow_ups.is_empty());

    // Rejected references and positions do not mutate the chain.
    let unknown = projects
        .submit_follow_up("p1", "X", "# X\n", "TASK-999", None)
        .await
        .unwrap_err();
    assert!(matches!(unknown, FactoryError::UnknownTask(_)), "{unknown:?}");
    let bad_position = projects
        .submit_follow_up("p1", "X", "# X\n", &a.id, Some("middle"))
        .await
        .unwrap_err();
    assert!(matches!(bad_position, FactoryError::User(_)), "{bad_position:?}");

    // Dependency links survive a restart.
    let reopened = open_isolated_store(&tmp.path().join("factory.db"), tmp.path()).await;
    let tasks = reopened.list_tasks(Some("p1")).await.unwrap();
    assert_eq!(tasks.len(), 4);
    let b_restarted = reopened.get_task(&b.id).await.unwrap().unwrap();
    assert_eq!(b_restarted.depends_on.as_deref(), Some(a.id.as_str()));
    assert_eq!(b_restarted.follow_ups, vec![c.id.clone()]);
    let a_listed = tasks.iter().find(|t| t.id == a.id).unwrap();
    assert_eq!(a_listed.follow_ups, vec![b.id.clone()]);
}

#[tokio::test]
async fn automatic_release_and_next_insertion_while_running() {
    let tmp = tempfile::tempdir().unwrap();
    let store = open_isolated_store(&tmp.path().join("factory.db"), tmp.path()).await;
    register_project(&store, "p2").await;
    let a = submit(&store, "p2", "A").await;
    let b = follow_up(&store, "p2", "B", &a.id, None).await;
    let c = follow_up(&store, "p2", "C", &b.id, None).await;
    let d = follow_up(&store, "p2", "D", &c.id, None).await;
    assert_eq!(b.state, TaskState::Blocked);
    assert_eq!(c.state, TaskState::Blocked);

    // A runs and succeeds; B is released, C and D stay blocked.
    let claimed_a = store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(claimed_a.id, a.id);
    complete(&store, &a.id, None).await;
    assert_eq!(store.get_task(&b.id).await.unwrap().unwrap().state, TaskState::Queued);
    assert_eq!(store.get_task(&c.id).await.unwrap().unwrap().state, TaskState::Blocked);
    assert_eq!(store.get_task(&d.id).await.unwrap().unwrap().state, TaskState::Blocked);

    // B runs. Insert Fix with position next: after running B, before C/D.
    let claimed_b = store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(claimed_b.id, b.id);
    let fix = follow_up(&store, "p2", "Fix", &b.id, Some("next")).await;
    assert_eq!(fix.state, TaskState::Blocked);
    assert_eq!(fix.depends_on.as_deref(), Some(b.id.as_str()));
    let b_running = store.get_task(&b.id).await.unwrap().unwrap();
    assert_eq!(b_running.state, TaskState::Running);
    assert_eq!(b_running.follow_ups, vec![fix.id.clone()]);
    let c_after = store.get_task(&c.id).await.unwrap().unwrap();
    assert_eq!(c_after.depends_on.as_deref(), Some(fix.id.as_str()));
    assert_eq!(c_after.follow_ups, vec![d.id.clone()]);
    assert_eq!(c_after.state, TaskState::Blocked);
    // Nothing else is claimable while B runs and the rest are blocked.
    assert!(store.claim_next_task().await.unwrap().is_none());

    // B succeeds: only Fix is released.
    complete(&store, &b.id, None).await;
    assert_eq!(store.get_task(&fix.id).await.unwrap().unwrap().state, TaskState::Queued);
    assert_eq!(store.get_task(&c.id).await.unwrap().unwrap().state, TaskState::Blocked);

    let claimed_fix = store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(claimed_fix.id, fix.id);
    complete(&store, &fix.id, None).await;
    assert_eq!(store.get_task(&c.id).await.unwrap().unwrap().state, TaskState::Queued);
    let claimed_c = store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(claimed_c.id, c.id);
    complete(&store, &c.id, None).await;
    assert_eq!(store.get_task(&d.id).await.unwrap().unwrap().state, TaskState::Queued);
}

#[tokio::test]
async fn next_insertion_without_running_precedes_pending_and_respects_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let store = open_isolated_store(&tmp.path().join("factory.db"), tmp.path()).await;
    register_project(&store, "p3").await;

    // Completed A, pending B: next inserts between A and B.
    let a = submit(&store, "p3", "A").await;
    let b = follow_up(&store, "p3", "B", &a.id, None).await;
    let _ = store.claim_next_task().await.unwrap().unwrap();
    complete(&store, &a.id, None).await;
    assert_eq!(store.get_task(&b.id).await.unwrap().unwrap().state, TaskState::Queued);
    let n = follow_up(&store, "p3", "N", &a.id, Some("next")).await;
    assert_eq!(n.state, TaskState::Queued);
    assert_eq!(n.depends_on.as_deref(), Some(a.id.as_str()));
    let b_now = store.get_task(&b.id).await.unwrap().unwrap();
    assert_eq!(b_now.depends_on.as_deref(), Some(n.id.as_str()));
    assert_eq!(b_now.state, TaskState::Blocked);
    let claimed = store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(claimed.id, n.id);
    complete(&store, &n.id, None).await;
    assert_eq!(store.get_task(&b.id).await.unwrap().unwrap().state, TaskState::Queued);
    assert_eq!(store.claim_next_task().await.unwrap().unwrap().id, b.id);
    complete(&store, &b.id, None).await;

    // Failed X, pending Y: next inserts after X, so the new task respects
    // the unresolved failure and remains blocked before Y.
    let x = submit(&store, "p3", "X").await;
    let y = follow_up(&store, "p3", "Y", &x.id, None).await;
    let claimed_x = store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(claimed_x.id, x.id);
    fail(&store, &x.id, "EXHAUSTED", "boom").await;
    assert_eq!(store.get_task(&y.id).await.unwrap().unwrap().state, TaskState::Blocked);
    let f = follow_up(&store, "p3", "F", &x.id, Some("next")).await;
    assert_eq!(f.state, TaskState::Blocked);
    assert_eq!(f.depends_on.as_deref(), Some(x.id.as_str()));
    let y_now = store.get_task(&y.id).await.unwrap().unwrap();
    assert_eq!(y_now.depends_on.as_deref(), Some(f.id.as_str()));
    assert_eq!(y_now.state, TaskState::Blocked);
}

#[tokio::test]
async fn recovery_retry_fix_skip_and_cancel_remaining() {
    touch_factory_home();
    let tmp = tempfile::tempdir().unwrap();
    let store = open_isolated_store(&tmp.path().join("factory.db"), tmp.path()).await;
    register_project(&store, "p4").await;

    // --- Retry: downstream stays blocked until the retried task succeeds.
    let a = submit(&store, "p4", "A").await;
    let b = follow_up(&store, "p4", "B", &a.id, None).await;
    let c = follow_up(&store, "p4", "C", &b.id, None).await;
    let _ = store.claim_next_task().await.unwrap().unwrap();
    complete(&store, &a.id, None).await;
    assert_eq!(store.claim_next_task().await.unwrap().unwrap().id, b.id);
    fail(&store, &b.id, "EXHAUSTED", "boom").await;
    assert_eq!(store.get_task(&c.id).await.unwrap().unwrap().state, TaskState::Blocked);
    assert!(store.claim_next_task().await.unwrap().is_none());
    let retried = lifecycle::retry(&store, &b.id).await.unwrap();
    assert_eq!(retried.state, TaskState::Queued);
    assert_eq!(store.get_task(&c.id).await.unwrap().unwrap().state, TaskState::Blocked);
    assert_eq!(store.claim_next_task().await.unwrap().unwrap().id, b.id);
    complete(&store, &b.id, None).await;
    assert_eq!(store.get_task(&c.id).await.unwrap().unwrap().state, TaskState::Queued);
    assert_eq!(store.claim_next_task().await.unwrap().unwrap().id, c.id);
    complete(&store, &c.id, None).await;

    // --- Insert fix: corrective task runs on the same branch before B is
    // retried; C stays blocked until B succeeds.
    let a2 = submit(&store, "p4", "A2").await;
    let b2 = follow_up(&store, "p4", "B2", &a2.id, None).await;
    let c2 = follow_up(&store, "p4", "C2", &b2.id, None).await;
    let _ = store.claim_next_task().await.unwrap().unwrap();
    complete(&store, &a2.id, None).await;
    assert_eq!(store.claim_next_task().await.unwrap().unwrap().id, b2.id);
    fail(&store, &b2.id, "EXHAUSTED", "boom").await;
    let fix = lifecycle::insert_fix(&store, &b2.id, "Fix B2", "# Fix B2\n")
        .await
        .unwrap();
    assert_eq!(fix.state, TaskState::Queued);
    assert_eq!(fix.depends_on.as_deref(), Some(a2.id.as_str()));
    assert_eq!(fix.branch, b2.branch);
    assert_eq!(
        store.get_task(&b2.id).await.unwrap().unwrap().depends_on.as_deref(),
        Some(fix.id.as_str())
    );
    // Retrying B2 before the fix succeeds is rejected; C2 remains blocked.
    let early = lifecycle::retry(&store, &b2.id).await.unwrap_err();
    assert!(
        matches!(early, FactoryError::TaskActionRejected { .. }),
        "{early:?}"
    );
    assert_eq!(store.get_task(&c2.id).await.unwrap().unwrap().state, TaskState::Blocked);
    assert_eq!(store.claim_next_task().await.unwrap().unwrap().id, fix.id);
    complete(&store, &fix.id, None).await;
    let b2_still_failed = store.get_task(&b2.id).await.unwrap().unwrap();
    assert_eq!(display_state(&b2_still_failed), "failed");
    assert_eq!(store.get_task(&c2.id).await.unwrap().unwrap().state, TaskState::Blocked);
    let retried2 = lifecycle::retry(&store, &b2.id).await.unwrap();
    assert_eq!(retried2.state, TaskState::Queued);
    assert_eq!(store.get_task(&c2.id).await.unwrap().unwrap().state, TaskState::Blocked);
    assert_eq!(store.claim_next_task().await.unwrap().unwrap().id, b2.id);
    complete(&store, &b2.id, None).await;
    assert_eq!(store.get_task(&c2.id).await.unwrap().unwrap().state, TaskState::Queued);
    assert_eq!(store.claim_next_task().await.unwrap().unwrap().id, c2.id);
    complete(&store, &c2.id, None).await;

    // --- Skip: failed B3 is bypassed and C3 released; failure history kept.
    let a3 = submit(&store, "p4", "A3").await;
    let b3 = follow_up(&store, "p4", "B3", &a3.id, None).await;
    let c3 = follow_up(&store, "p4", "C3", &b3.id, None).await;
    let _ = store.claim_next_task().await.unwrap().unwrap();
    complete(&store, &a3.id, None).await;
    assert_eq!(store.claim_next_task().await.unwrap().unwrap().id, b3.id);
    fail(&store, &b3.id, "EXHAUSTED", "boom").await;
    store
        .record_event(&b3.id, "attempt_finished", "attempt 1/1: EXHAUSTED")
        .await
        .unwrap();
    let skipped = lifecycle::skip(&store, &b3.id).await.unwrap();
    assert_eq!(display_state(&skipped), "skipped");
    assert_eq!(store.get_task(&c3.id).await.unwrap().unwrap().state, TaskState::Queued);
    let events = store.task_events(&b3.id).await.unwrap();
    assert!(events.iter().any(|e| e.kind == "attempt_finished"));
    assert!(events.iter().any(|e| e.kind == "recovery_skipped"));
    assert!(events.iter().any(|e| e.kind == "result_failed"));
    assert_eq!(store.claim_next_task().await.unwrap().unwrap().id, c3.id);
    complete(&store, &c3.id, None).await;

    // --- Cancel remaining: pending downstream suffix is cancelled.
    let a4 = submit(&store, "p4", "A4").await;
    let b4 = follow_up(&store, "p4", "B4", &a4.id, None).await;
    let c4 = follow_up(&store, "p4", "C4", &b4.id, None).await;
    let d4 = follow_up(&store, "p4", "D4", &c4.id, None).await;
    let _ = store.claim_next_task().await.unwrap().unwrap();
    complete(&store, &a4.id, None).await;
    assert_eq!(store.claim_next_task().await.unwrap().unwrap().id, b4.id);
    fail(&store, &b4.id, "EXHAUSTED", "boom").await;
    let cancelled = lifecycle::cancel_remaining(&store, &b4.id).await.unwrap();
    assert_eq!(cancelled, vec![c4.id.clone(), d4.id.clone()]);
    assert_eq!(display_state(&store.get_task(&c4.id).await.unwrap().unwrap()), "cancelled");
    assert_eq!(display_state(&store.get_task(&d4.id).await.unwrap().unwrap()), "cancelled");
    assert!(store.claim_next_task().await.unwrap().is_none());
    assert_eq!(display_state(&store.get_task(&b4.id).await.unwrap().unwrap()), "failed");

    // --- Cancelled predecessor never releases its successor.
    let e = submit(&store, "p4", "E").await;
    let f = follow_up(&store, "p4", "F", &e.id, None).await;
    let withdrawn = store.withdraw_task(&e.id).await.unwrap();
    assert_eq!(display_state(&withdrawn), "withdrawn");
    assert_eq!(store.get_task(&f.id).await.unwrap().unwrap().state, TaskState::Blocked);
}

#[tokio::test]
async fn follow_up_reuses_branch_commits_with_fresh_context_across_restart() {
    let case = setup_repo().await;
    let a = submit(&case.store, &case.project_id, "First").await;

    let first = RecordingExecutor::new(|req| {
        std::fs::write(req.worktree.join("a.txt"), "a\n")?;
        Ok(())
    });
    let first_probe = first.clone();
    let exec_a: Arc<dyn Executor> = Arc::new(first);
    let done_a = drive(&case.store, exec_a).await;
    assert_eq!(display_state(&done_a), "completed");
    let branch = done_a.branch.clone().expect("branch evidence");
    let commit_a = done_a.commit.clone().expect("commit a");
    assert_eq!(git(&case.repo, &["rev-list", "--count", &format!("main..{branch}")]), "1");

    let b = follow_up(&case.store, &case.project_id, "Second", &a.id, None).await;
    assert_eq!(b.state, TaskState::Queued);
    assert_eq!(b.branch.as_deref(), Some(branch.as_str()));

    let second = RecordingExecutor::new(|req| {
        if !req.worktree.join("a.txt").exists() {
            return Err(FactoryError::user("preceding commit file missing from worktree"));
        }
        std::fs::write(req.worktree.join("b.txt"), "b\n")?;
        Ok(())
    });
    let second_probe = second.clone();
    let exec_b: Arc<dyn Executor> = Arc::new(second);
    let done_b = drive(&case.store, exec_b).await;
    assert_eq!(display_state(&done_b), "completed");
    assert_eq!(done_b.branch.as_deref(), Some(branch.as_str()));
    let commit_b = done_b.commit.clone().expect("commit b");
    assert_ne!(commit_a, commit_b);
    git(&case.repo, &["merge-base", "--is-ancestor", &commit_a, &commit_b]);
    assert_eq!(git(&case.repo, &["show", &format!("{branch}:a.txt")]), "a");
    assert_eq!(git(&case.repo, &["show", &format!("{branch}:b.txt")]), "b");
    assert_eq!(git(&case.repo, &["rev-list", "--count", &format!("main..{branch}")]), "2");
    let worktree_b = Path::new(done_b.workspace_path.as_deref().unwrap()).join("worktree");
    assert!(!worktree_b.exists(), "successful follow-up worktree should be cleaned up");

    // Fresh agent context: own task, preceding summary/references, no reuse
    // of the previous session or session directory.
    let calls_a = first_probe.calls();
    let calls_b = second_probe.calls();
    assert_eq!(calls_a.len(), 1);
    assert_eq!(calls_b.len(), 1);
    assert_eq!(calls_a[0].task_id, a.id);
    assert_eq!(calls_b[0].task_id, b.id);
    assert!(calls_a[0].session_id.is_none());
    assert!(calls_b[0].session_id.is_none());
    assert_ne!(calls_a[0].session_dir, calls_b[0].session_dir);
    assert_eq!(done_a.session_id.as_deref(), Some("session-TASK-001"));
    assert_eq!(done_b.session_id.as_deref(), Some("session-TASK-002"));
    let b_prompt = &calls_b[0].spec;
    assert!(b_prompt.contains("# Second"), "{b_prompt}");
    assert!(b_prompt.contains("# Preceding task context"), "{b_prompt}");
    assert!(b_prompt.contains("fresh agent context"), "{b_prompt}");
    assert!(b_prompt.contains(&a.id), "{b_prompt}");
    assert!(b_prompt.contains(&commit_a), "{b_prompt}");
    assert!(b_prompt.contains(&branch), "{b_prompt}");

    // Completed chain, application restart, then another follow-up: branch
    // remains available and execution continues from its latest commit.
    let restarted = open_isolated_store(&case.db_path, case._tmp.path()).await;
    let c = follow_up(&restarted, &case.project_id, "Third", &b.id, None).await;
    assert_eq!(c.state, TaskState::Queued);
    assert_eq!(c.branch.as_deref(), Some(branch.as_str()));
    let third = RecordingExecutor::new(|req| {
        if !req.worktree.join("b.txt").exists() {
            return Err(FactoryError::user("latest branch commit missing after restart"));
        }
        std::fs::write(req.worktree.join("c.txt"), "c\n")?;
        Ok(())
    });
    let third_probe = third.clone();
    let exec_c: Arc<dyn Executor> = Arc::new(third);
    let done_c = drive(&restarted, exec_c).await;
    assert_eq!(display_state(&done_c), "completed");
    let commit_c = done_c.commit.clone().expect("commit c");
    git(&case.repo, &["merge-base", "--is-ancestor", &commit_b, &commit_c]);
    assert_eq!(git(&case.repo, &["rev-list", "--count", &format!("main..{branch}")]), "3");
    assert_eq!(git(&case.repo, &["show", &format!("{branch}:c.txt")]), "c");
    assert!(third_probe.calls()[0].spec.contains(&b.id));
}

#[tokio::test]
async fn corrective_task_runs_on_branch_then_retry_preserves_commits() {
    touch_factory_home();
    let case = setup_repo().await;
    let a = submit(&case.store, &case.project_id, "Root A").await;
    let first = RecordingExecutor::new(|req| {
        std::fs::write(req.worktree.join("a.txt"), "a\n")?;
        Ok(())
    });
    let exec_a: Arc<dyn Executor> = Arc::new(first);
    let done_a = drive(&case.store, exec_a).await;
    assert_eq!(display_state(&done_a), "completed");
    let branch = done_a.branch.clone().unwrap();
    let commit_a = done_a.commit.clone().unwrap();

    let b = follow_up(&case.store, &case.project_id, "Failing B", &a.id, None).await;
    let c = follow_up(&case.store, &case.project_id, "Downstream C", &b.id, None).await;
    assert_eq!(b.state, TaskState::Queued);
    assert_eq!(c.state, TaskState::Blocked);
    let claimed_b = case.store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(claimed_b.id, b.id);
    let failing = RecordingExecutor::new(|req| {
        std::fs::write(req.worktree.join("partial.txt"), "partial\n")?;
        return Err(FactoryError::user("simulated executor failure"));
    });
    let failing_probe = failing.clone();
    let exec_fail: Arc<dyn Executor> = Arc::new(failing);
    let orchestrator = Orchestrator::new(case.store.clone(), Git::new(), exec_fail);
    orchestrator.run_task(claimed_b).await.unwrap();
    let b_failed = case.store.get_task(&b.id).await.unwrap().unwrap();
    assert_eq!(display_state(&b_failed), "failed");
    assert_eq!(b_failed.failure_stage, Some(Stage::Execution));
    assert_eq!(failing_probe.calls().len(), 1);
    assert_eq!(
        case.store.get_task(&c.id).await.unwrap().unwrap().state,
        TaskState::Blocked
    );
    assert!(case.store.claim_next_task().await.unwrap().is_none());

    let fix = lifecycle::insert_fix(&case.store, &b.id, "Fix B", "# Fix B\n")
        .await
        .unwrap();
    assert_eq!(fix.state, TaskState::Queued);
    assert_eq!(fix.branch.as_deref(), Some(branch.as_str()));
    let claimed_fix = case.store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(claimed_fix.id, fix.id);
    let fixer = RecordingExecutor::new(|req| {
        std::fs::write(req.worktree.join("fix.txt"), "fixed\n")?;
        Ok(())
    });
    let exec_fix: Arc<dyn Executor> = Arc::new(fixer);
    let orchestrator = Orchestrator::new(case.store.clone(), Git::new(), exec_fix);
    orchestrator.run_task(claimed_fix).await.unwrap();
    let fix_done = case.store.get_task(&fix.id).await.unwrap().unwrap();
    assert_eq!(display_state(&fix_done), "completed");
    let commit_fix = fix_done.commit.clone().unwrap();
    assert_eq!(fix_done.branch.as_deref(), Some(branch.as_str()));
    git(&case.repo, &["merge-base", "--is-ancestor", &commit_a, &commit_fix]);
    assert_eq!(git(&case.repo, &["rev-list", "--count", &format!("main..{branch}")]), "2");
    // Failed B and downstream C remain failed/blocked after the corrective
    // task succeeds; B's failure history is preserved.
    assert_eq!(display_state(&case.store.get_task(&b.id).await.unwrap().unwrap()), "failed");
    assert!(case.store.task_attempts(&b.id).await.unwrap().len() >= 1);
    assert_eq!(
        case.store.get_task(&c.id).await.unwrap().unwrap().state,
        TaskState::Blocked
    );

    let retried = lifecycle::retry(&case.store, &b.id).await.unwrap();
    assert_eq!(retried.state, TaskState::Queued);
    assert_eq!(
        case.store.get_task(&c.id).await.unwrap().unwrap().state,
        TaskState::Blocked
    );
    let claimed_b2 = case.store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(claimed_b2.id, b.id);
    let retry_exec = RecordingExecutor::new(|req| {
        if !req.worktree.join("fix.txt").exists() {
            return Err(FactoryError::user("corrective commit missing on reused branch"));
        }
        if !req.worktree.join("partial.txt").exists() {
            return Err(FactoryError::user("failed working copy was discarded"));
        }
        std::fs::write(req.worktree.join("final.txt"), "final\n")?;
        Ok(())
    });
    let exec_retry: Arc<dyn Executor> = Arc::new(retry_exec);
    let orchestrator = Orchestrator::new(case.store.clone(), Git::new(), exec_retry);
    orchestrator.run_task(claimed_b2).await.unwrap();
    let b_done = case.store.get_task(&b.id).await.unwrap().unwrap();
    assert_eq!(display_state(&b_done), "completed");
    let commit_b = b_done.commit.clone().unwrap();
    assert_eq!(b_done.branch.as_deref(), Some(branch.as_str()));
    git(&case.repo, &["merge-base", "--is-ancestor", &commit_fix, &commit_b]);
    assert_eq!(git(&case.repo, &["rev-list", "--count", &format!("main..{branch}")]), "3");
    assert_eq!(git(&case.repo, &["show", &format!("{branch}:a.txt")]), "a");
    assert_eq!(git(&case.repo, &["show", &format!("{branch}:fix.txt")]), "fixed");
    assert_eq!(git(&case.repo, &["show", &format!("{branch}:final.txt")]), "final");
    assert_eq!(git(&case.repo, &["show", &format!("{branch}:partial.txt")]), "partial");
    assert_eq!(
        case.store.get_task(&c.id).await.unwrap().unwrap().state,
        TaskState::Queued
    );
}

#[tokio::test]
async fn unavailable_inherited_branch_fails_without_fallback_or_execution() {
    let case = setup_repo().await;
    let base_head = git(&case.repo, &["rev-parse", "main"]);
    let a = submit(&case.store, &case.project_id, "Root").await;
    let first = RecordingExecutor::new(|req| {
        std::fs::write(req.worktree.join("a.txt"), "a\n")?;
        Ok(())
    });
    let exec_a: Arc<dyn Executor> = Arc::new(first);
    let done_a = drive(&case.store, exec_a).await;
    let branch = done_a.branch.clone().unwrap();
    assert_eq!(
        git(&case.repo, &["rev-parse", &branch]),
        done_a.commit.clone().expect("commit a")
    );

    let b = follow_up(&case.store, &case.project_id, "Needs Branch", &a.id, None).await;
    assert_eq!(b.state, TaskState::Queued);
    git(&case.repo, &["branch", "-D", &branch]);
    assert!(git_fails(
        &case.repo,
        &["rev-parse", "--verify", &format!("refs/heads/{branch}")]
    ));

    let probe = RecordingExecutor::new(|req| {
        std::fs::write(req.worktree.join("unexpected.txt"), "x\n")?;
        Ok(())
    });
    let probe_calls = probe.clone();
    let exec_b: Arc<dyn Executor> = Arc::new(probe);
    let claimed = case.store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(claimed.id, b.id);
    let orchestrator = Orchestrator::new(case.store.clone(), Git::new(), exec_b);
    orchestrator.run_task(claimed).await.unwrap();
    let failed = case.store.get_task(&b.id).await.unwrap().unwrap();
    assert_eq!(display_state(&failed), "failed");
    assert_eq!(failed.failure_stage, Some(Stage::WorkspaceCreation));
    let detail = failed.failure_detail.as_deref().unwrap_or("");
    assert!(detail.contains("inherited branch"), "{detail}");
    assert!(detail.contains("unavailable"), "{detail}");
    assert!(probe_calls.calls().is_empty(), "executor must not run");
    assert!(
        git_fails(
            &case.repo,
            &["rev-parse", "--verify", &format!("refs/heads/{branch}")]
        ),
        "missing inherited branch must not be recreated"
    );
    assert_eq!(git(&case.repo, &["rev-parse", "main"]), base_head);
}

#[tokio::test]
async fn branch_isolation_and_concurrent_follow_up_submissions() {
    touch_factory_home();
    let tmp = tempfile::tempdir().unwrap();
    let store = open_isolated_store(&tmp.path().join("factory.db"), tmp.path()).await;
    register_project(&store, "p7").await;
    let a = submit(&store, "p7", "Root").await;
    let _ = store.claim_next_task().await.unwrap().unwrap();
    // Workspace creation persists the deterministic branch; simulate that
    // before recording completion (no executor runs in this test).
    let root_branch = factory::task::task_branch_name(&a.id, &a.title);
    sqlx::query("UPDATE tasks SET branch = ? WHERE id = ?")
        .bind(&root_branch)
        .bind(&a.id)
        .execute(store.pool())
        .await
        .unwrap();
    // Reload so `a.branch` reflects the persisted branch from above.
    let a = store.get_task(&a.id).await.unwrap().unwrap();
    complete(&store, &a.id, None).await;

    // Four concurrent append submissions produce one consistent linear chain.
    let mut handles = Vec::new();
    for i in 0..4 {
        let store = store.clone();
        let root_id = a.id.clone();
        handles.push(tokio::spawn(async move {
            Projects::new(&store)
                .submit_follow_up("p7", &format!("F{i}"), "# spec\n", &root_id, Some("append"))
                .await
                .unwrap()
                .id
        }));
    }
    let mut ids = Vec::new();
    for handle in handles {
        ids.push(handle.await.unwrap());
    }
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 4, "concurrent submissions produced duplicate ids");
    let tasks = store.list_tasks(Some("p7")).await.unwrap();
    assert_eq!(tasks.len(), 5);
    let mut order = vec![a.id.clone()];
    let mut cursor = a.id.clone();
    for _ in 0..4 {
        let current = store.get_task(&cursor).await.unwrap().unwrap();
        assert_eq!(current.follow_ups.len(), 1, "branching chain at {}", current.id);
        let next = current.follow_ups[0].clone();
        assert!(!order.contains(&next), "cycle or duplicate in chain");
        order.push(next.clone());
        cursor = next;
    }
    let tail = store.get_task(&cursor).await.unwrap().unwrap();
    assert!(tail.follow_ups.is_empty());
    for (idx, id) in order.iter().enumerate().skip(1) {
        let task = store.get_task(id).await.unwrap().unwrap();
        assert_eq!(task.depends_on.as_deref(), Some(order[idx - 1].as_str()));
        assert_eq!(task.branch, a.branch);
        assert!(task.branch_inherited);
    }
    // Only the head of the pending suffix is queued; the rest are blocked.
    let queued_ids: Vec<String> = tasks
        .iter()
        .filter(|t| t.state == TaskState::Queued)
        .map(|t| t.id.clone())
        .collect();
    assert_eq!(queued_ids.len(), 1);
    let claimed = store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(claimed.id, queued_ids[0]);
    assert!(store.claim_next_task().await.unwrap().is_none());

    // Branch isolation: a second queued task manually placed on the same
    // branch cannot be claimed while the first runs, while an independent
    // branch remains claimable.
    register_project(&store, "p8").await;
    let solo = submit(&store, "p8", "Independent").await;
    sqlx::query("UPDATE tasks SET state = 'queued', branch = ?, depends_on = NULL WHERE id = ?")
        .bind(claimed.branch.as_deref())
        .bind(&order[order.len() - 1])
        .execute(store.pool())
        .await
        .unwrap();
    let next_claim = store.claim_next_task().await.unwrap().unwrap();
    assert_eq!(next_claim.id, solo.id, "independent branch should be claimable");
    assert_ne!(next_claim.branch.as_deref(), claimed.branch.as_deref());
    // Competing claims on the shared branch yield nothing while it is busy.
    let (left, right) = tokio::join!(store.claim_next_task(), store.claim_next_task());
    assert!(left.unwrap().is_none());
    assert!(right.unwrap().is_none());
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

fn mcp_tool_failed(response: &serde_json::Value) -> bool {
    response.get("error").is_some()
        || response
            .get("result")
            .and_then(|r| r.get("isError"))
            .and_then(|e| e.as_bool())
            .unwrap_or(false)
}

#[test]
fn mcp_submit_task_dependencies_validation_and_outputs() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let store = open_isolated_store(&home.join("factory.db"), home).await;
        store
            .register_project("demo", "/tmp/demo", "Demo", "main")
            .await
            .unwrap();
        let root = Projects::new(&store)
            .submit("demo", "Root", "# Root\n")
            .await
            .unwrap();
        assert_eq!(root.id, "TASK-001");
    });

    let requests = [
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}),
        serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
        serde_json::json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"submit_task","arguments":{"project":"demo","title":"Bad ref","specification":"# Bad\n","follow_up_to":"TASK-999"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"submit_task","arguments":{"project":"demo","title":"Bad pos","specification":"# Bad\n","follow_up_to":"TASK-001","position":"middle"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"list_tasks","arguments":{"project":"demo"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"submit_task","arguments":{"project":"demo","title":"Follow","specification":"# Follow\n","follow_up_to":"TASK-001","position":"append"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"submit_task","arguments":{"project":"demo","title":"Solo","specification":"# Solo\n"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"get_task","arguments":{"task_id":"TASK-002"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"list_tasks","arguments":{"project":"demo"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"get_task","arguments":{"task_id":"TASK-003"}}}),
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
    for name in [
        "submit_task",
        "retry_task",
        "insert_fix",
        "skip_task",
        "cancel_remaining",
    ] {
        assert!(
            tools.iter().any(|t| t["name"] == name),
            "missing MCP tool {name}"
        );
    }
    assert!(mcp_tool_failed(&responses[&3]), "unknown reference accepted");
    assert!(mcp_tool_failed(&responses[&4]), "unsupported position accepted");

    // Rejected submissions leave the chain and task count untouched.
    let after_reject = mcp_tool_json(&responses[&5]);
    assert_eq!(after_reject.as_array().unwrap().len(), 1);

    let receipt_follow = mcp_tool_json(&responses[&6]);
    assert_eq!(receipt_follow["task_id"], "TASK-002");
    assert_eq!(receipt_follow["status"], "blocked");
    let receipt_solo = mcp_tool_json(&responses[&7]);
    assert_eq!(receipt_solo["task_id"], "TASK-003");
    assert_eq!(receipt_solo["status"], "queued");

    let detail_b = mcp_tool_json(&responses[&8]);
    assert_eq!(detail_b["state"], "blocked");
    assert_eq!(detail_b["depends_on"], "TASK-001");
    assert_eq!(detail_b["follow_ups"].as_array().unwrap().len(), 0);

    let listed = mcp_tool_json(&responses[&9]);
    let listed = listed.as_array().unwrap();
    assert_eq!(listed.len(), 3);
    let root = listed.iter().find(|t| t["id"] == "TASK-001").unwrap();
    assert!(root["depends_on"].is_null());
    assert_eq!(root["follow_ups"][0], "TASK-002");
    let follow = listed.iter().find(|t| t["id"] == "TASK-002").unwrap();
    assert_eq!(follow["depends_on"], "TASK-001");
    assert_eq!(follow["state"], "blocked");

    let detail_solo = mcp_tool_json(&responses[&10]);
    assert_eq!(detail_solo["state"], "queued");
    assert!(detail_solo["depends_on"].is_null());
    assert_eq!(detail_solo["follow_ups"].as_array().unwrap().len(), 0);
}
