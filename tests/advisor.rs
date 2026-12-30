#![cfg(any(target_os = "macos", target_os = "linux"))]

//! Advisor review coverage: configuration resolution, read-only sandbox
//! isolation, discovery/verification memory, budgets, exhaustion/error
//! decisions, durable records, interruption, retry and stale-candidate
//! protection.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use factory::config::{resolve_advisor, ExecutorCatalog, ProjectConfig};
use factory::error::{FactoryError, Result as FactoryResult};
use factory::executor::{
    shell_quote, AdvisorRequest, CommandExecutor, ExecutionOutcome, ExecutionRequest, Executor,
};
use factory::git::Git;
use factory::lifecycle;
use factory::orchestrator::Orchestrator;
use factory::projects::Projects;
use factory::secrets::{CredentialStore, MachineConfig, SecretError};
use factory::storage::{Store, TaskRecord};
use factory::task::{Stage, TaskState};
use tokio::sync::Notify;

static FACTORY_HOME: LazyLock<PathBuf> = LazyLock::new(|| {
    let dir = std::env::temp_dir().join(format!("factory-advisor-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("FACTORY_HOME", &dir);
    dir
});

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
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
    fn set(&self, name: &str, _value: &str) -> Result<(), SecretError> {
        Err(SecretError::Unavailable {
            name: name.to_string(),
            message: "unused test credential store".to_string(),
        })
    }

    fn get(&self, _name: &str) -> Result<Option<String>, SecretError> {
        Ok(None)
    }

    fn delete(&self, _name: &str) -> Result<bool, SecretError> {
        Ok(false)
    }
}

struct Fixture {
    _tmp: tempfile::TempDir,
    tmp: PathBuf,
    repo: PathBuf,
    machine: PathBuf,
    db: PathBuf,
    name: String,
    project_id: String,
}

impl Fixture {
    fn new() -> Self {
        touch_factory_home();
        let tmp = tempfile::tempdir().unwrap();
        let tmp_path = tmp.path().to_path_buf();
        let repo = tmp_path.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["config", "user.name", "Test"]);
        std::fs::write(repo.join("README.md"), "base\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "base"]);
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let name = format!("adv-{}-{}", std::process::id(), id);
        let project_id = slug::slugify(&name);
        let machine = tmp_path.join("machine.toml");
        let db = tmp_path.join("factory.db");
        Self {
            _tmp: tmp,
            tmp: tmp_path,
            repo,
            machine,
            db,
            name,
            project_id,
        }
    }

    fn write_project_config(&self, body: &str) {
        let text = body.replace("{NAME}", &self.name);
        let dir = self.repo.join(".factory");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), text).unwrap();
    }

    fn write_machine_config(&self, body: &str) {
        std::fs::write(&self.machine, body).unwrap();
    }

    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.tmp.join(name);
        std::fs::write(&path, body).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    fn command(script: &Path) -> String {
        format!("/bin/sh {}", shell_quote(&script.to_string_lossy()))
    }

    async fn init_store(&self) -> Store {
        let store = Store::open(&self.db)
            .await
            .unwrap()
            .with_machine_config_path(&self.machine)
            .with_credentials(Arc::new(NoCreds));
        let (parsed, created) = Projects::new(&store).init(&self.repo).await.unwrap();
        assert!(!created, "fixture must write project config before init");
        assert_eq!(slug::slugify(&parsed.project.name), self.project_id);
        store
    }

    fn executor(&self) -> CommandExecutor {
        CommandExecutor::with_machine_config(Arc::new(NoCreds), self.machine.clone())
            .with_task_logs_dir(self.tmp.join("task-logs"))
    }

    fn executor_with_secret(&self, name: &str, value: &str) -> CommandExecutor {
        let key = name.to_string();
        let secret = value.to_string();
        self.executor().with_env_provider(Arc::new(move |name: &str| {
            (name == key).then(|| secret.clone())
        }))
    }

    async fn submit(&self, store: &Store, title: &str, spec: &str) -> TaskRecord {
        Projects::new(store)
            .submit(&self.project_id, title, spec)
            .await
            .unwrap()
    }

    async fn run_next(
        &self,
        store: &Store,
        executor: Arc<dyn Executor>,
    ) -> TaskRecord {
        let claimed = store.claim_next_task().await.unwrap().unwrap();
        let orchestrator = Orchestrator::new(store.clone(), Git::new(), executor);
        orchestrator.run_task(claimed.clone()).await.unwrap();
        store.get_task(&claimed.id).await.unwrap().unwrap()
    }
}

fn finding(statement: &str) -> serde_json::Value {
    serde_json::json!({
        "basis": "requirement",
        "statement": statement,
        "requirement": format!("Requirement: {statement}"),
        "evidence": format!("Evidence for {statement}"),
        "location": "work.txt:1",
        "consequence": format!("Consequence of {statement}"),
        "expected": format!("Expected for {statement}"),
    })
}

fn discovery(verdict: &str, findings: Vec<serde_json::Value>) -> String {
    serde_json::json!({
        "verdict": verdict,
        "findings": findings,
        "suggestions": ["optional non-blocking suggestion"],
    })
    .to_string()
}

fn verification(
    verdict: &str,
    decisions: Vec<serde_json::Value>,
    regressions: Vec<serde_json::Value>,
) -> String {
    serde_json::json!({
        "verdict": verdict,
        "decisions": decisions,
        "regressions": regressions,
        "suggestions": [],
    })
    .to_string()
}

fn decision(id: &str, resolved: bool, reason: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "decision": if resolved { "resolved" } else { "unresolved" },
        "reason": reason,
    })
}

fn ok_output(output: &str) -> ExecutionOutcome {
    ExecutionOutcome {
        success: true,
        timed_out: false,
        exit_code: Some(0),
        output: output.to_string(),
        session_id: None,
    }
}

fn ok_impl() -> ExecutionOutcome {
    ExecutionOutcome {
        success: true,
        timed_out: false,
        exit_code: Some(0),
        output: "ok".to_string(),
        session_id: None,
    }
}

type ImplBehavior =
    Box<dyn Fn(&ExecutionRequest) -> FactoryResult<ExecutionOutcome> + Send + Sync>;
type ReviewBehavior =
    Box<dyn Fn(&AdvisorRequest) -> FactoryResult<ExecutionOutcome> + Send + Sync>;

struct ReviewGate {
    target: usize,
    armed: std::sync::atomic::AtomicBool,
    started: Notify,
    release: Notify,
}

impl ReviewGate {
    fn new(target: usize) -> Arc<Self> {
        Arc::new(Self {
            target,
            armed: std::sync::atomic::AtomicBool::new(true),
            started: Notify::new(),
            release: Notify::new(),
        })
    }
}

#[derive(Clone)]
struct RecordedImpl {
    attempt: u32,
    specification: String,
}

struct ScriptedAdvisorExecutor {
    impl_calls: Mutex<Vec<RecordedImpl>>,
    review_calls: Mutex<Vec<AdvisorRequest>>,
    impl_behavior: ImplBehavior,
    review_behavior: ReviewBehavior,
    gate: Option<Arc<ReviewGate>>,
}

impl ScriptedAdvisorExecutor {
    fn new<F, G>(impl_behavior: F, review_behavior: G) -> Arc<Self>
    where
        F: Fn(&ExecutionRequest) -> FactoryResult<ExecutionOutcome> + Send + Sync + 'static,
        G: Fn(&AdvisorRequest) -> FactoryResult<ExecutionOutcome> + Send + Sync + 'static,
    {
        Arc::new(Self {
            impl_calls: Mutex::new(Vec::new()),
            review_calls: Mutex::new(Vec::new()),
            impl_behavior: Box::new(impl_behavior),
            review_behavior: Box::new(review_behavior),
            gate: None,
        })
    }

    fn with_gate<F, G>(impl_behavior: F, review_behavior: G, gate: Arc<ReviewGate>) -> Arc<Self>
    where
        F: Fn(&ExecutionRequest) -> FactoryResult<ExecutionOutcome> + Send + Sync + 'static,
        G: Fn(&AdvisorRequest) -> FactoryResult<ExecutionOutcome> + Send + Sync + 'static,
    {
        Arc::new(Self {
            impl_calls: Mutex::new(Vec::new()),
            review_calls: Mutex::new(Vec::new()),
            impl_behavior: Box::new(impl_behavior),
            review_behavior: Box::new(review_behavior),
            gate: Some(gate),
        })
    }

    fn impl_calls(&self) -> Vec<RecordedImpl> {
        self.impl_calls.lock().unwrap().clone()
    }

    fn review_calls(&self) -> Vec<AdvisorRequest> {
        self.review_calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl Executor for ScriptedAdvisorExecutor {
    async fn execute(&self, req: ExecutionRequest) -> FactoryResult<ExecutionOutcome> {
        self.impl_calls.lock().unwrap().push(RecordedImpl {
            attempt: req.attempt,
            specification: req.specification.clone(),
        });
        (self.impl_behavior)(&req)
    }

    async fn review(
        &self,
        req: AdvisorRequest,
        _log: Option<Arc<factory::log_reporter::LogReporter>>,
    ) -> FactoryResult<ExecutionOutcome> {
        let call_index = {
            let mut calls = self.review_calls.lock().unwrap();
            calls.push(req.clone());
            calls.len()
        };
        if let Some(gate) = &self.gate {
            if gate.target == call_index && gate.armed.swap(false, Ordering::SeqCst) {
                gate.started.notify_one();
                gate.release.notified().await;
            }
        }
        (self.review_behavior)(&req)
    }
}

fn write_scripted_configs(
    fixture: &Fixture,
    impl_attempts: u32,
    max_rounds: u32,
    strict: bool,
    validation: &[&str],
) -> String {
    let commands = validation
        .iter()
        .map(|c| format!("{c:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    let project = format!(
        r#"
[project]
name = "{{NAME}}"
default_executor = "impl"

[executors.impl]
command = "unused-impl"
timeout_seconds = 10
max_attempts = {impl_attempts}

[validation]
commands = [{commands}]
timeout_seconds = 10

[permissions]
allow = ["file_write", "network", "subprocess"]

[advisor]
executor = "review"
max_rounds = {max_rounds}
strict = {strict}
"#
    );
    fixture.write_project_config(&project);
    let machine = r#"
[executors.review]
command = "unused-review"
timeout_seconds = 10
max_attempts = 1
"#;
    fixture.write_machine_config(machine);
    project
}

fn write_real_configs(
    fixture: &Fixture,
    impl_script: &Path,
    reviewer_command: &str,
    reviewer_timeout: u64,
    validation: &[&str],
    advisor_project: &str,
    machine_extra: &str,
) {
    let commands = validation
        .iter()
        .map(|c| format!("{c:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    let project = format!(
        r#"
[project]
name = "{{NAME}}"
default_executor = "impl"

[executors.impl]
command = {}
timeout_seconds = 10
max_attempts = 5

[validation]
commands = [{commands}]
timeout_seconds = 10

[permissions]
allow = ["file_write", "network", "subprocess"]
{advisor_project}
"#,
        format!("{:?}", Fixture::command(impl_script))
    );
    fixture.write_project_config(&project);
    let machine = format!(
        r#"
[executors.review]
command = {}
timeout_seconds = {reviewer_timeout}
max_attempts = 2
{machine_extra}
"#,
        format!("{:?}", reviewer_command)
    );
    fixture.write_machine_config(&machine);
}

fn find_file(dir: &Path, name: &str) -> bool {
    if dir.join(name).is_file() {
        return true;
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.path().is_dir() && find_file(&entry.path(), name) {
                return true;
            }
        }
    }
    false
}

// A1 configuration resolution: absent, global, project override/disable,
// invalid alias/rounds and explicit same alias reuse.
#[tokio::test]
async fn a1_config_resolution_covers_absent_global_override_disabled_and_invalid() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    fixture.write_machine_config(
        r#"
[executors.review]
command = "review-cmd"
[executors.alt]
command = "alt-cmd"
[advisor]
executor = "review"
max_rounds = 2
strict = true
"#,
    );
    fixture.write_project_config(
        r#"
[project]
name = "{NAME}"
[executors.impl]
command = "impl-cmd"
"#,
    );
    let load = || {
        let project = ProjectConfig::load(&fixture.repo).unwrap();
        let machine = MachineConfig::load_from(&fixture.machine).unwrap();
        let catalog = ExecutorCatalog::new(&project, &machine).unwrap();
        (project, machine, catalog)
    };

    // Global configured, project inherits everything.
    let (project, machine, catalog) = load();
    let resolved = resolve_advisor(&project, &machine, &catalog).unwrap();
    assert!(resolved.enabled);
    let reviewer = resolved.resolved.as_ref().unwrap();
    assert_eq!(reviewer.alias, "review");
    assert_eq!(resolved.policy.max_rounds, 2);
    assert!(resolved.policy.strict);

    // Project overrides executor and rounds, inherits strict.
    fixture.write_project_config(
        r#"
[project]
name = "{NAME}"
[executors.impl]
command = "impl-cmd"
[advisor]
executor = "alt"
max_rounds = 1
"#,
    );
    let (project, machine, catalog) = load();
    let resolved = resolve_advisor(&project, &machine, &catalog).unwrap();
    assert!(resolved.enabled);
    assert_eq!(resolved.resolved.as_ref().unwrap().alias, "alt");
    assert_eq!(resolved.policy.max_rounds, 1);
    assert!(resolved.policy.strict);

    // Project disables inherited review.
    fixture.write_project_config(
        r#"
[project]
name = "{NAME}"
[executors.impl]
command = "impl-cmd"
[advisor]
enabled = false
"#,
    );
    let (project, machine, catalog) = load();
    let resolved = resolve_advisor(&project, &machine, &catalog).unwrap();
    assert!(!resolved.enabled);
    assert!(resolved.resolved.is_none());

    // Missing alias is rejected, never substituted with the implementation executor.
    fixture.write_project_config(
        r#"
[project]
name = "{NAME}"
[executors.impl]
command = "impl-cmd"
[advisor]
executor = "missing"
"#,
    );
    let project = ProjectConfig::load(&fixture.repo).unwrap();
    let machine = MachineConfig::load_from(&fixture.machine).unwrap();
    let err = ExecutorCatalog::new(&project, &machine)
        .unwrap_err()
        .to_string();
    assert!(err.contains("advisor.executor 'missing'"), "{err}");
    assert!(!err.contains("impl-cmd"), "{err}");

    // Non-positive rounds rejected at config load and resolution.
    fixture.write_project_config(
        r#"
[project]
name = "{NAME}"
[executors.impl]
command = "impl-cmd"
[advisor]
executor = "review"
max_rounds = 0
"#,
    );
    let err = ProjectConfig::load(&fixture.repo).unwrap_err().to_string();
    assert!(err.contains("advisor.max_rounds"), "{err}");
    let machine_zero = fixture.tmp.join("zero.toml");
    std::fs::write(
        &machine_zero,
        "[executors.review]\ncommand = \"r\"\n[advisor]\nexecutor = \"review\"\nmax_rounds = 0\n",
    )
    .unwrap();
    let err = MachineConfig::load_from(&machine_zero).unwrap_err().to_string();
    assert!(err.contains("advisor.max_rounds"), "{err}");

    // Explicitly reusing the implementation alias is allowed.
    fixture.write_machine_config("[executors.review]\ncommand = \"review-cmd\"\n[executors.alt]\ncommand = \"alt-cmd\"\n");
    fixture.write_project_config(
        r#"
[project]
name = "{NAME}"
default_executor = "review"
[executors.review]
command = "same-cmd"
[advisor]
executor = "review"
"#,
    );
    let (project, machine, catalog) = load();
    let resolved = resolve_advisor(&project, &machine, &catalog).unwrap();
    assert!(resolved.enabled);
    assert_eq!(resolved.resolved.as_ref().unwrap().alias, "review");
    assert_eq!(resolved.policy.max_rounds, 3);
    assert!(!resolved.policy.strict);

    // Absent effective section is disabled and valid.
    fixture.write_machine_config(
        "[executors.review]\ncommand = \"review-cmd\"\n",
    );
    fixture.write_project_config(
        r#"
[project]
name = "{NAME}"
[executors.impl]
command = "impl-cmd"
"#,
    );
    let (project, machine, catalog) = load();
    let resolved = resolve_advisor(&project, &machine, &catalog).unwrap();
    assert!(!resolved.enabled);
    assert!(resolved.resolved.is_none());
}

#[tokio::test]
async fn a1_absent_and_disabled_zero_launches_and_read_only_sandbox() {
    let _serial = SERIAL.lock().await;
    for disabled in [false, true] {
        let fixture = Fixture::new();
        let impl_script = fixture.script(
            &format!("impl-{disabled}.sh"),
            "#!/bin/sh\necho candidate > candidate.txt\n",
        );
        let reviewer_script = fixture.script(
            &format!("never-review-{disabled}.sh"),
            "#!/bin/sh\necho '{\"verdict\":\"approve\",\"findings\":[]}'\n",
        );
        let reviewer_cmd = Fixture::command(&reviewer_script);
        let advisor_section = if disabled {
            "[advisor]\nenabled = false\n"
        } else {
            ""
        };
        write_real_configs(
            &fixture,
            &impl_script,
            &reviewer_cmd,
            10,
            &["test -f candidate.txt"],
            advisor_section,
            if disabled {
                "[advisor]\nexecutor = \"review\"\nmax_rounds = 3\n"
            } else {
                ""
            },
        );
        let store = fixture.init_store().await;
        let task = fixture.submit(&store, "No review", "# Spec\nNo review.\n").await;
        let done = fixture
            .run_next(&store, Arc::new(fixture.executor()))
            .await;
        assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
        assert_eq!(done.attempts_used, 1);
        assert!(done.commit.is_some());
        let runs = store.advisor_summaries(&task.id).await.unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "SKIPPED");
        assert_eq!(runs[0].used_rounds, 0);
        assert_eq!(runs[0].max_rounds, 0);
        let run = store.advisor_run_for_task(&task.id, 1).await.unwrap().unwrap();
        assert!(store.advisor_reviews(run.id).await.unwrap().is_empty());
    }

    // Read-only sandbox: tracked, untracked and protected writes are denied,
    // while isolated scratch writes succeed and repository state is unchanged.
    let fixture = Fixture::new();
    let impl_script = fixture.script(
        "impl-rw.sh",
        "#!/bin/sh\necho candidate > candidate.txt\n",
    );
    let reviewer_script = fixture.script(
        "review-ro.sh",
        r#"#!/bin/sh
if echo evil > README.md 2>/dev/null; then exit 31; fi
if echo evil > evil.txt 2>/dev/null; then exit 32; fi
if echo evil > .git 2>/dev/null; then exit 33; fi
if echo evil > "$1" 2>/dev/null; then exit 34; fi
if echo evil > "$2" 2>/dev/null; then exit 35; fi
if echo evil > "$3" 2>/dev/null; then exit 36; fi
if ! echo ok > "$TMPDIR/scratch-probe" 2>/dev/null; then exit 37; fi
printf '{"verdict":"approve","findings":[],"suggestions":[]}'
"#,
    );
    let repo_config = fixture.repo.join(".factory/config.toml");
    let git_config = fixture.repo.join(".git/config");
    let reviewer_command = format!(
        "{} {} {} {}",
        Fixture::command(&reviewer_script),
        shell_quote(&repo_config.to_string_lossy()),
        shell_quote(&fixture.machine.to_string_lossy()),
        shell_quote(&git_config.to_string_lossy()),
    );
    write_real_configs(
        &fixture,
        &impl_script,
        &reviewer_command,
        10,
        &["test -f candidate.txt"],
        "[advisor]\nexecutor = \"review\"\nmax_rounds = 3\n",
        "",
    );
    let before_project = std::fs::read_to_string(&repo_config).unwrap();
    let before_machine = std::fs::read_to_string(&fixture.machine).unwrap();
    let before_git = std::fs::read_to_string(&git_config).unwrap();
    let store = fixture.init_store().await;
    let task = fixture.submit(&store, "Read only", "# Spec\nRead-only review.\n").await;
    let done = fixture
        .run_next(&store, Arc::new(fixture.executor()))
        .await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"), "{:?}", done.failure_detail);
    let branch = done.branch.as_ref().unwrap();
    assert_eq!(git(&fixture.repo, &["show", &format!("{branch}:README.md")]), "base");
    assert_eq!(
        git(&fixture.repo, &["show", &format!("{branch}:candidate.txt")]),
        "candidate"
    );
    assert!(git_fails(
        &fixture.repo,
        &["cat-file", "-e", &format!("{branch}:evil.txt")]
    ));
    assert_eq!(std::fs::read_to_string(&repo_config).unwrap(), before_project);
    assert_eq!(std::fs::read_to_string(&fixture.machine).unwrap(), before_machine);
    assert_eq!(std::fs::read_to_string(&git_config).unwrap(), before_git);
    let ws = PathBuf::from(done.workspace_path.as_ref().unwrap());
    assert!(find_file(&ws.join("advisor"), "scratch-probe"));
    let runs = store.advisor_summaries(&task.id).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, "APPROVED");
}

#[tokio::test]
async fn a1_persistent_review_alias_uses_fresh_isolated_sessions_without_session_args() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    let impl_script = fixture.script(
        "impl-persist.sh",
        r#"#!/bin/sh
echo "attempt $FACTORY_ATTEMPT" > attempt.txt
if [ "$FACTORY_ATTEMPT" = "2" ]; then echo fixed > fixed.txt; fi
"#,
    );
    let reviewer_script = fixture.script(
        "review-persist.sh",
        r#"#!/bin/sh
if [ "$#" -ne 1 ] || [ "$1" != "--start" ]; then exit 41; fi
if [ -n "$FACTORY_SESSION_PATH" ]; then exit 42; fi
echo seen > "$FACTORY_SESSION_DIR/marker" || exit 43
if [ "$FACTORY_ADVISOR_MODE" = "discovery" ]; then
  printf '{"verdict":"blockers","findings":[{"basis":"requirement","statement":"add fixed file","requirement":"Implement fixed file","evidence":"fixed.txt is missing","location":"fixed.txt","consequence":"requirement unmet","expected":"fixed.txt exists"}],"suggestions":[]}'
else
  printf '{"verdict":"approve","decisions":[{"id":"F1","decision":"resolved","reason":"fixed.txt was added"}],"regressions":[],"suggestions":[]}'
fi
"#,
    );
    let reviewer_command = Fixture::command(&reviewer_script);
    write_real_configs(
        &fixture,
        &impl_script,
        &reviewer_command,
        10,
        &["test -f attempt.txt"],
        "[advisor]\nexecutor = \"review\"\nmax_rounds = 3\n",
        "",
    );
    fixture.write_machine_config(
        &format!(
            r#"
[executors.review]
command = {}
timeout_seconds = 10
max_attempts = 1

[executors.review.session]
mode = "persistent"
start_args = "--start"
resume_args = "--resume"
"#,
            format!("{:?}", reviewer_command)
        ),
    );
    let store = fixture.init_store().await;
    let task = fixture.submit(&store, "Fresh sessions", "# Spec\nReview.\n").await;
    let done = fixture
        .run_next(&store, Arc::new(fixture.executor()))
        .await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"), "{:?}", done.failure_detail);
    assert_eq!(done.attempts_used, 2);
    let run = store.advisor_run_for_task(&task.id, 1).await.unwrap().unwrap();
    let reviews = store.advisor_reviews(run.id).await.unwrap();
    let completed: Vec<_> = reviews.iter().filter(|r| r.status == "completed").collect();
    assert_eq!(completed.len(), 2);
    assert_eq!(completed[0].mode, "discovery");
    assert_eq!(completed[1].mode, "verification");
    assert_eq!(completed[0].attempt_number, 1);
    assert_eq!(completed[1].attempt_number, 2);
    let ws = PathBuf::from(done.workspace_path.as_ref().unwrap());
    let scratch_session_dirs: Vec<PathBuf> = std::fs::read_dir(ws.join("advisor/run-1"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path().join("session/marker"))
        .filter(|path| path.is_file())
        .collect();
    assert_eq!(
        scratch_session_dirs.len(),
        2,
        "each advisor invocation must have its own fresh isolated session directory"
    );
    assert_ne!(scratch_session_dirs[0], scratch_session_dirs[1]);
    assert_eq!(
        std::fs::read_to_string(scratch_session_dirs[0].parent().unwrap().join("marker")).unwrap(),
        "seen\n"
    );
}

// A2 structured memory: zero findings approves immediately; two blockers,
// one resolved, verification receives only outstanding work plus history;
// missing/invented blockers rejected; critical regression handled separately.
#[tokio::test]
async fn a2_memory_discovery_verification_repair_and_approval() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    write_scripted_configs(&fixture, 5, 3, false, &["test -f work.txt"]);
    let store = fixture.init_store().await;
    let task = fixture.submit(&store, "Memory", "# Spec\nImplement A and B.\n").await;
    let review_counter = Arc::new(AtomicUsize::new(0));
    let rc = review_counter.clone();
    let executor = ScriptedAdvisorExecutor::new(
        |req| {
            std::fs::write(req.worktree.join("work.txt"), "work\n").unwrap();
            std::fs::write(
                req.worktree.join(format!("attempt{}.txt", req.attempt)),
                format!("attempt {}\n", req.attempt),
            )
            .unwrap();
            Ok(ok_impl())
        },
        move |req| {
            let call = rc.fetch_add(1, Ordering::SeqCst) + 1;
            match call {
                1 => {
                    assert_eq!(req.mode, "discovery");
                    assert_eq!(req.round, 1);
                    assert!(req.prompt.contains("Implement A and B"));
                    assert!(req.prompt.contains("attempt1.txt"));
                    assert!(req.prompt.contains("Verdict: PASS"));
                    assert!(req.prompt.contains(".factory/config.toml"));
                    assert!(req.prompt.contains("read-only"));
                    Ok(ok_output(&discovery(
                        "blockers",
                        vec![finding("A missing"), finding("B missing")],
                    )))
                }
                2 => {
                    assert_eq!(req.mode, "verification");
                    assert_eq!(req.round, 2);
                    assert!(req.prompt.contains("F1") && req.prompt.contains("F2"));
                    assert!(req.prompt.contains("A missing") && req.prompt.contains("B missing"));
                    assert!(req.prompt.contains("attempt2.txt"), "changes since prior review");
                    assert!(req.prompt.contains("Repair summary"));
                    Ok(ok_output(&verification(
                        "blockers",
                        vec![
                            decision("F1", true, "A fixed by repair"),
                            decision("F2", false, "B still missing"),
                        ],
                        vec![],
                    )))
                }
                3 => {
                    assert_eq!(req.mode, "verification");
                    assert_eq!(req.round, 3);
                    // Only outstanding F2 remains open; F1 is closed history.
                    let outstanding = req
                        .prompt
                        .split("## Outstanding findings (open IDs)")
                        .nth(1)
                        .unwrap()
                        .split("## Previous decisions")
                        .next()
                        .unwrap();
                    assert!(outstanding.contains("F2"), "{outstanding}");
                    assert!(!outstanding.contains("F1"), "{outstanding}");
                    let history = req
                        .prompt
                        .split("## Previous decisions")
                        .nth(1)
                        .unwrap()
                        .split("## Repair summary")
                        .next()
                        .unwrap();
                    assert!(history.contains("F1"), "{history}");
                    assert!(history.contains("A fixed by repair"), "{history}");
                    Ok(ok_output(&verification(
                        "approve",
                        vec![decision("F2", true, "B fixed by repair")],
                        vec![],
                    )))
                }
                other => panic!("unexpected review call {other}"),
            }
        },
    );
    let done = fixture.run_next(&store, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"), "{:?}", done.failure_detail);
    assert_eq!(done.attempts_used, 3);
    assert_eq!(executor.impl_calls().len(), 3);
    assert_eq!(executor.review_calls().len(), 3);
    // Repair prompts carry blocking evidence and only outstanding findings.
    let calls = executor.impl_calls();
    assert!(calls[1].specification.contains("A missing"));
    assert!(calls[1].specification.contains("B missing"));
    assert!(calls[2].specification.contains("F2"));
    assert!(calls[2].specification.contains("B missing"));
    assert!(!calls[2].specification.contains("### F1"));
    let run = store.advisor_run_for_task(&task.id, 1).await.unwrap().unwrap();
    assert_eq!(run.status, "APPROVED");
    assert_eq!(store.advisor_completed_round_count(run.id).await.unwrap(), 3);
    let findings = store.advisor_findings(run.id).await.unwrap();
    assert_eq!(findings.len(), 2);
    assert_eq!(findings[0].finding_key, "F1");
    assert_eq!(findings[1].finding_key, "F2");
    assert!(findings.iter().all(|f| f.status == "resolved"));
    let decisions = store.advisor_decisions(run.id).await.unwrap();
    assert_eq!(decisions.len(), 3);
    let summary = store.advisor_summary(&task.id).await.unwrap().unwrap();
    assert_eq!(summary.status, "APPROVED");
    assert_eq!(summary.used_rounds, 3);
    assert_eq!(summary.allowed_rounds, 3);
    assert!(summary.unresolved.is_empty());
}

#[tokio::test]
async fn a2_zero_findings_approves_immediately_and_suggestions_ignored() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    write_scripted_configs(&fixture, 3, 3, false, &["test -f work.txt"]);
    let store = fixture.init_store().await;
    let task = fixture.submit(&store, "Approve", "# Spec\nJust approve.\n").await;
    let executor = ScriptedAdvisorExecutor::new(
        |req| {
            std::fs::write(req.worktree.join("work.txt"), "ok").unwrap();
            Ok(ok_impl())
        },
        |_req| {
            Ok(ok_output(
                r#"{"verdict":"approve","findings":[],"suggestions":["style nit only"]}"#,
            ))
        },
    );
    let done = fixture.run_next(&store, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(executor.impl_calls().len(), 1);
    assert_eq!(executor.review_calls().len(), 1);
    let run = store.advisor_run_for_task(&task.id, 1).await.unwrap().unwrap();
    assert_eq!(run.status, "APPROVED");
    assert_eq!(store.advisor_completed_round_count(run.id).await.unwrap(), 1);
}

#[tokio::test]
async fn a2_malformed_and_invented_blockers_are_advisor_errors_and_regressions_tracked() {
    let _serial = SERIAL.lock().await;
    // Missing verification decision -> Advisor ERROR, no commit.
    for (name, invalid_verification) in [
        (
            "missing",
            r#"{"verdict":"blockers","decisions":[{"id":"F1","decision":"resolved","reason":"ok"}],"regressions":[]}"#,
        ),
        (
            "invented",
            r#"{"verdict":"blockers","decisions":[{"id":"F1","decision":"resolved","reason":"ok"}],"findings":[{"basis":"requirement","statement":"new","requirement":"new req","evidence":"e","consequence":"c","expected":"x"}],"regressions":[]}"#,
        ),
        (
            "reopen",
            r#"{"verdict":"blockers","decisions":[{"id":"F1","decision":"resolved","reason":"ok"},{"id":"F9","decision":"unresolved","reason":"x"}],"regressions":[]}"#,
        ),
    ] {
        let fixture = Fixture::new();
        write_scripted_configs(&fixture, 5, 3, false, &["test -f work.txt"]);
        let store = fixture.init_store().await;
        let task = fixture.submit(&store, name, "# Spec\nTwo findings.\n").await;
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_clone = counter.clone();
        let executor = ScriptedAdvisorExecutor::new(
            |req| {
                std::fs::write(req.worktree.join("work.txt"), "ok").unwrap();
                Ok(ok_impl())
            },
            move |req| {
                let call = counter_clone.fetch_add(1, Ordering::SeqCst) + 1;
                if call == 1 {
                    Ok(ok_output(&discovery(
                        "blockers",
                        vec![finding("A missing"), finding("B missing")],
                    )))
                } else {
                    assert_eq!(req.mode, "verification");
                    Ok(ok_output(invalid_verification))
                }
            },
        );
        let done = fixture.run_next(&store, executor.clone()).await;
        assert_eq!(done.outcome.as_deref(), Some("ERROR"), "case {name}");
        assert_eq!(done.failure_stage, Some(Stage::Advisory), "case {name}");
        assert!(done.commit.is_none(), "case {name}");
        assert!(done.failure_detail.as_deref().unwrap().contains("invalid advisory response"));
        let run = store.advisor_run_for_task(&task.id, 1).await.unwrap().unwrap();
        assert_eq!(run.status, "ERROR");
        let reviews = store.advisor_reviews(run.id).await.unwrap();
        let errors: Vec<_> = reviews.iter().filter(|r| r.status == "error").collect();
        assert_eq!(errors.len(), 1, "case {name}");
        assert_eq!(errors[0].error_kind.as_deref(), Some("invalid_response"));
        assert_eq!(executor.review_calls().len(), 2);
        let summary = store.advisor_summary(&task.id).await.unwrap().unwrap();
        assert_eq!(summary.status, "ERROR");
        assert!(summary.error_detail.unwrap().contains("invalid advisory response"));
    }

    // Evidenced critical repair regression recorded separately and resolved
    // within the same budgets before approval.
    let fixture = Fixture::new();
    write_scripted_configs(&fixture, 5, 3, false, &["test -f work.txt"]);
    let store = fixture.init_store().await;
    let task = fixture.submit(&store, "Regression", "# Spec\nFix bug.\n").await;
    let counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = counter.clone();
    let executor = ScriptedAdvisorExecutor::new(
        |req| {
            std::fs::write(req.worktree.join("work.txt"), "ok").unwrap();
            std::fs::write(
                req.worktree.join(format!("a{}.txt", req.attempt)),
                "work",
            )
            .unwrap();
            Ok(ok_impl())
        },
        move |req| {
            let call = counter_clone.fetch_add(1, Ordering::SeqCst) + 1;
            match call {
                1 => Ok(ok_output(&discovery(
                    "blockers",
                    vec![finding("Original bug")],
                ))),
                2 => {
                    assert_eq!(req.mode, "verification");
                    let regression = serde_json::json!({
                        "basis": "defect",
                        "statement": "Repair broke startup",
                        "requirement": "Existing startup must keep working",
                        "evidence": "main path now errors",
                        "location": "main.rs:10",
                        "consequence": "process crashes",
                        "expected": "process starts",
                        "causal_evidence": "test passes before repair attempt 2 and fails after",
                    });
                    Ok(ok_output(&verification(
                        "blockers",
                        vec![decision("F1", true, "original fixed")],
                        vec![regression],
                    )))
                }
                3 => {
                    assert_eq!(req.mode, "verification");
                    let outstanding = req
                        .prompt
                        .split("## Outstanding findings (open IDs)")
                        .nth(1)
                        .unwrap()
                        .split("## Previous decisions")
                        .next()
                        .unwrap();
                    assert!(outstanding.contains("F2"), "{outstanding}");
                    assert!(outstanding.contains("Repair broke startup"), "{outstanding}");
                    Ok(ok_output(&verification(
                        "approve",
                        vec![decision("F2", true, "startup regression fixed")],
                        vec![],
                    )))
                }
                other => panic!("unexpected verification call {other}"),
            }
        },
    );
    let done = fixture.run_next(&store, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"), "{:?}", done.failure_detail);
    let run = store.advisor_run_for_task(&task.id, 1).await.unwrap().unwrap();
    let findings = store.advisor_findings(run.id).await.unwrap();
    let regression = findings.iter().find(|f| f.finding_key == "F2").unwrap();
    assert_eq!(regression.origin, "repair_regression");
    assert_eq!(regression.status, "resolved");
    assert!(regression.causal_evidence.as_deref().unwrap().contains("before repair attempt 2"));
    assert_eq!(store.advisor_completed_round_count(run.id).await.unwrap(), 3);
}

// A3 separate budgets across validation failures, SKIPPED disclosure and
// failed final validation never waived.
#[tokio::test]
async fn a3_reviews_only_after_validated_attempts_and_skipped_disclosure() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    write_scripted_configs(
        &fixture,
        5,
        4,
        false,
        &["case \"$(cat attempt.txt)\" in 1|4) exit 1;; *) exit 0;; esac"],
    );
    let store = fixture.init_store().await;
    let task = fixture.submit(&store, "Budgets", "# Spec\nFive attempts.\n").await;
    let counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = counter.clone();
    let executor = ScriptedAdvisorExecutor::new(
        |req| {
            std::fs::write(req.worktree.join("attempt.txt"), req.attempt.to_string()).unwrap();
            Ok(ok_impl())
        },
        move |req| {
            let call = counter_clone.fetch_add(1, Ordering::SeqCst) + 1;
            match call {
                1 => {
                    assert_eq!(req.mode, "discovery");
                    Ok(ok_output(&discovery(
                        "blockers",
                        vec![finding("Needs another change")],
                    )))
                }
                2 => Ok(ok_output(&verification(
                    "blockers",
                    vec![decision("F1", false, "still failing")],
                    vec![],
                ))),
                3 => Ok(ok_output(&verification(
                    "approve",
                    vec![decision("F1", true, "fixed")],
                    vec![],
                ))),
                other => panic!("unexpected review call {other}"),
            }
        },
    );
    let done = fixture.run_next(&store, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"), "{:?}", done.failure_detail);
    assert_eq!(executor.impl_calls().len(), 5);
    assert_eq!(executor.review_calls().len(), 3);
    let attempts: Vec<u32> = executor.impl_calls().iter().map(|c| c.attempt).collect();
    assert_eq!(attempts, vec![1, 2, 3, 4, 5]);
    let run = store.advisor_run_for_task(&task.id, 1).await.unwrap().unwrap();
    let completed: Vec<_> = store
        .advisor_reviews(run.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.status == "completed")
        .collect();
    assert_eq!(completed.len(), 3);
    assert_eq!(
        completed.iter().map(|r| r.attempt_number).collect::<Vec<_>>(),
        vec![2, 3, 5]
    );
    assert_eq!(done.attempts_used, 5);

    // No configured checks: advisory still runs after SKIPPED validation and
    // the prompt explicitly discloses SKIPPED.
    let fixture = Fixture::new();
    write_scripted_configs(&fixture, 2, 3, false, &[]);
    let store = fixture.init_store().await;
    let task = fixture.submit(&store, "Skipped", "# Spec\nSkipped validation.\n").await;
    let executor = ScriptedAdvisorExecutor::new(
        |req| {
            std::fs::write(req.worktree.join("anything.txt"), "ok").unwrap();
            Ok(ok_impl())
        },
        |req| {
            assert!(req.prompt.contains("SKIPPED — no validation commands are configured"));
            Ok(ok_output(&discovery("approve", vec![])))
        },
    );
    let done = fixture.run_next(&store, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(executor.review_calls().len(), 1);
    let report: serde_json::Value =
        serde_json::from_str(done.validation_json.as_deref().unwrap()).unwrap();
    assert_eq!(report["skipped"], true);
    let run = store.advisor_run_for_task(&task.id, 1).await.unwrap().unwrap();
    let reviews = store.advisor_reviews(run.id).await.unwrap();
    assert_eq!(reviews[0].status, "completed");

    // A failed final validation is never waived by the advisor.
    let fixture = Fixture::new();
    write_scripted_configs(&fixture, 2, 3, false, &["exit 1"]);
    let store = fixture.init_store().await;
    fixture.submit(&store, "Fail", "# Spec\nAlways failing validation.\n").await;
    let executor = ScriptedAdvisorExecutor::new(
        |req| {
            std::fs::write(req.worktree.join("work.txt"), "ok").unwrap();
            Ok(ok_impl())
        },
        |_req| panic!("advisor must never run on failed validation"),
    );
    let done = fixture.run_next(&store, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("EXHAUSTED"));
    assert_eq!(done.failure_stage, Some(Stage::Validation));
    assert!(done.commit.is_none());
    assert_eq!(executor.review_calls().len(), 0);
}

// A4 exhaustion rows, strict vs non-strict, actual branch/worktree,
// dependency eligibility, warnings and no extra repair.
#[tokio::test]
async fn a4_exhaustion_modes_branch_worktree_warnings_and_dependencies() {
    let _serial = SERIAL.lock().await;
    // Non-strict round budget exhaustion finalizes with warnings and releases
    // the dependent follow-up.
    let fixture = Fixture::new();
    write_scripted_configs(&fixture, 3, 1, false, &["test -f work.txt"]);
    let store = fixture.init_store().await;
    let task = fixture.submit(&store, "Round exhausted", "# Spec\nOne round.\n").await;
    let follow_up = Projects::new(&store)
        .submit_follow_up(
            &fixture.project_id,
            "Follow up",
            "# Spec\nFollow up.\n",
            &task.id,
            None,
        )
        .await
        .unwrap();
    let executor = ScriptedAdvisorExecutor::new(
        |req| {
            std::fs::write(req.worktree.join("work.txt"), "ok").unwrap();
            Ok(ok_impl())
        },
        |_req| Ok(ok_output(&discovery("blockers", vec![finding("Still broken")]))),
    );
    let done = fixture.run_next(&store, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"), "{:?}", done.failure_detail);
    assert_eq!(done.attempts_used, 1);
    assert_eq!(executor.impl_calls().len(), 1, "no extra repair after final round");
    assert_eq!(executor.review_calls().len(), 1);
    assert!(done.commit.is_some());
    assert!(!Path::new(done.workspace_path.as_deref().unwrap()).join("worktree").exists());
    let branch = done.branch.as_ref().unwrap();
    assert_eq!(git(&fixture.repo, &["show", &format!("{branch}:work.txt")]), "ok");
    let summary = store.advisor_summary(&task.id).await.unwrap().unwrap();
    assert_eq!(summary.status, "EXHAUSTED");
    assert_eq!(summary.exhaustion_cause.as_deref(), Some("round_budget"));
    assert_eq!(summary.used_rounds, 1);
    assert_eq!(summary.unresolved.len(), 1);
    assert_eq!(summary.unresolved[0].id, "F1");
    assert!(!summary.unresolved[0].reason.is_empty());
    let released = store.get_task(&follow_up.id).await.unwrap().unwrap();
    assert_eq!(released.state, TaskState::Queued, "non-strict finalize releases successor");
    let events = store.task_events(&task.id).await.unwrap();
    assert!(events
        .iter()
        .any(|e| e.kind == "advisory_exhausted" && e.detail.as_deref().unwrap().contains("round_budget")));

    // Strict round-budget exhaustion fails EXHAUSTED at advisory stage, keeps
    // the worktree and leaves the dependent follow-up blocked.
    let fixture = Fixture::new();
    write_scripted_configs(&fixture, 3, 1, true, &["test -f work.txt"]);
    let store = fixture.init_store().await;
    let task = fixture.submit(&store, "Round strict", "# Spec\nOne strict round.\n").await;
    let follow_up = Projects::new(&store)
        .submit_follow_up(
            &fixture.project_id,
            "Follow up strict",
            "# Spec\nFollow up.\n",
            &task.id,
            None,
        )
        .await
        .unwrap();
    let executor = ScriptedAdvisorExecutor::new(
        |req| {
            std::fs::write(req.worktree.join("work.txt"), "ok").unwrap();
            Ok(ok_impl())
        },
        |_req| Ok(ok_output(&discovery("blockers", vec![finding("Still broken")]))),
    );
    let done = fixture.run_next(&store, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("EXHAUSTED"));
    assert_eq!(done.failure_stage, Some(Stage::Advisory));
    assert!(done.commit.is_none());
    assert_eq!(executor.impl_calls().len(), 1);
    assert!(Path::new(done.workspace_path.as_deref().unwrap()).join("worktree/work.txt").exists());
    assert_eq!(git(&fixture.repo, &["rev-list", "--count", "main..factory/TASK-001-round-strict"]), "0");
    let summary = store.advisor_summary(&task.id).await.unwrap().unwrap();
    assert_eq!(summary.status, "EXHAUSTED");
    assert_eq!(summary.exhaustion_cause.as_deref(), Some("round_budget"));
    let blocked = store.get_task(&follow_up.id).await.unwrap().unwrap();
    assert_eq!(blocked.state, TaskState::Blocked);

    // One execution attempt with unused rounds: attempt budget exhaustion.
    for strict in [false, true] {
        let fixture = Fixture::new();
        write_scripted_configs(&fixture, 1, 3, strict, &["test -f work.txt"]);
        let store = fixture.init_store().await;
        let task = fixture.submit(&store, "Attempt exhausted", "# Spec\nOne attempt.\n").await;
        let executor = ScriptedAdvisorExecutor::new(
            |req| {
                std::fs::write(req.worktree.join("work.txt"), "ok").unwrap();
                Ok(ok_impl())
            },
            |_req| Ok(ok_output(&discovery("blockers", vec![finding("Still broken")]))),
        );
        let done = fixture.run_next(&store, executor.clone()).await;
        assert_eq!(executor.impl_calls().len(), 1);
        let summary = store.advisor_summary(&task.id).await.unwrap().unwrap();
        assert_eq!(summary.status, "EXHAUSTED");
        assert_eq!(summary.exhaustion_cause.as_deref(), Some("attempt_budget"));
        assert_eq!(summary.unresolved.len(), 1);
        if strict {
            assert_eq!(done.outcome.as_deref(), Some("EXHAUSTED"));
            assert_eq!(done.failure_stage, Some(Stage::Advisory));
            assert!(done.commit.is_none());
            assert!(Path::new(done.workspace_path.as_deref().unwrap()).join("worktree/work.txt").exists());
        } else {
            assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
            assert!(done.commit.is_some());
        }
    }
}

// A5 timeout, nonzero exit and invalid output in both modes, one invocation,
// ERROR, preserved diagnostics/worktree and secret redaction.
#[tokio::test]
async fn a5_advisor_errors_stop_once_and_redact_secrets() {
    let _serial = SERIAL.lock().await;
    let secret = "advisor-synthetic-secret-value-98765";
    let cases = [
        ("timeout", "discovery", "sleep 5"),
        ("nonzero", "discovery", "echo \"$FACTORY_ADVISOR_SECRET\"; exit 7"),
        ("invalid", "discovery", "echo \"$FACTORY_ADVISOR_SECRET\"; echo not-json"),
        ("timeout", "verification", "if [ \"$FACTORY_ADVISOR_MODE\" = discovery ]; then printf '{\"verdict\":\"blockers\",\"findings\":[{\"basis\":\"requirement\",\"statement\":\"s\",\"requirement\":\"r\",\"evidence\":\"e\",\"location\":null,\"consequence\":\"c\",\"expected\":\"x\"}]}'; else sleep 5; fi"),
        ("nonzero", "verification", "if [ \"$FACTORY_ADVISOR_MODE\" = discovery ]; then printf '{\"verdict\":\"blockers\",\"findings\":[{\"basis\":\"requirement\",\"statement\":\"s\",\"requirement\":\"r\",\"evidence\":\"e\",\"location\":null,\"consequence\":\"c\",\"expected\":\"x\"}]}'; else echo \"$FACTORY_ADVISOR_SECRET\"; exit 7; fi"),
        ("invalid", "verification", "if [ \"$FACTORY_ADVISOR_MODE\" = discovery ]; then printf '{\"verdict\":\"blockers\",\"findings\":[{\"basis\":\"requirement\",\"statement\":\"s\",\"requirement\":\"r\",\"evidence\":\"e\",\"location\":null,\"consequence\":\"c\",\"expected\":\"x\"}]}'; else echo \"$FACTORY_ADVISOR_SECRET\"; echo not-json; fi"),
    ];
    for (kind, mode, body) in cases {
        let fixture = Fixture::new();
        let impl_script = fixture.script(
            &format!("impl-{kind}-{mode}.sh"),
            "#!/bin/sh\necho candidate > candidate.txt\n",
        );
        let reviewer_script = fixture.script(
            &format!("review-{kind}-{mode}.sh"),
            &format!("#!/bin/sh\n{body}\n"),
        );
        let reviewer_command = Fixture::command(&reviewer_script);
        write_real_configs(
            &fixture,
            &impl_script,
            &reviewer_command,
            1,
            &["test -f candidate.txt"],
            "[advisor]\nexecutor = \"review\"\nmax_rounds = 3\n",
            "[secrets]\nbackend = \"env\"\ninject = [\"FACTORY_ADVISOR_SECRET\"]\n",
        );
        let store = fixture.init_store().await;
        let task = fixture.submit(&store, kind, "# Spec\nReview failure.\n").await;
        let executor = Arc::new(fixture.executor_with_secret("FACTORY_ADVISOR_SECRET", secret));
        let done = fixture.run_next(&store, executor).await;
        assert_eq!(done.outcome.as_deref(), Some("ERROR"), "{kind}/{mode}");
        assert_eq!(done.failure_stage, Some(Stage::Advisory), "{kind}/{mode}");
        assert!(done.commit.is_none(), "{kind}/{mode}");
        let ws = PathBuf::from(done.workspace_path.as_ref().unwrap());
        assert!(ws.join("worktree").exists(), "{kind}/{mode} worktree preserved");
        let detail = done.failure_detail.as_deref().unwrap();
        assert!(!detail.contains(secret), "{kind}/{mode} leaked secret: {detail}");
        let run = store.advisor_run_for_task(&task.id, 1).await.unwrap().unwrap();
        assert_eq!(run.status, "ERROR", "{kind}/{mode}");
        let reviews = store.advisor_reviews(run.id).await.unwrap();
        let errors: Vec<_> = reviews.iter().filter(|r| r.status == "error").collect();
        assert_eq!(errors.len(), 1, "{kind}/{mode} exactly one failing invocation");
        let error = errors[0];
        let expected_kind = match kind {
            "timeout" => "timeout",
            "nonzero" => "process_failure",
            _ => "invalid_response",
        };
        assert_eq!(error.error_kind.as_deref(), Some(expected_kind), "{kind}/{mode}");
        assert_eq!(error.mode, mode, "{kind}/{mode}");
        assert!(!error.error_detail.as_deref().unwrap().contains(secret));
        if let Some(response) = &error.response_json {
            assert!(!response.contains(secret), "{kind}/{mode} response leaked secret");
        }
        let summary = store.advisor_summary(&task.id).await.unwrap().unwrap();
        assert_eq!(summary.status, "ERROR");
        if kind != "timeout" {
            let redacted_text = error
                .response_json
                .as_deref()
                .unwrap_or_else(|| error.error_detail.as_deref().unwrap_or(""));
            assert!(
                redacted_text.contains("[REDACTED]"),
                "{kind}/{mode}: expected redacted diagnostics, got {redacted_text}"
            );
        }
        if kind == "nonzero" {
            assert!(
                summary.error_detail.as_deref().unwrap().contains("[REDACTED]"),
                "{kind}/{mode}: {}",
                summary.error_detail.as_deref().unwrap()
            );
        }
        // Discovery errors invoked once; verification errors invoked once in
        // verification after one valid discovery round.
        let completed_count = reviews.iter().filter(|r| r.status == "completed").count();
        if mode == "discovery" {
            assert_eq!(completed_count, 0, "{kind}/{mode}");
        } else {
            assert_eq!(completed_count, 1, "{kind}/{mode}");
        }
        if mode == "verification" {
            assert_eq!(done.attempts_used, 2, "{kind}/{mode}");
        } else {
            assert_eq!(done.attempts_used, 1, "{kind}/{mode}");
        }
    }
}

#[tokio::test]
async fn a5_isolation_failure_fails_closed_as_advisor_error() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    write_scripted_configs(&fixture, 2, 3, false, &["test -f work.txt"]);
    let store = fixture.init_store().await;
    let task = fixture.submit(&store, "Isolation", "# Spec\nIsolation failure.\n").await;
    // The implementation succeeds, but the reviewer runs through an executor
    // whose sandbox is unavailable: fail closed with ERROR and no commit.
    struct NoSandboxReviewer;
    #[async_trait]
    impl Executor for NoSandboxReviewer {
        async fn execute(&self, req: ExecutionRequest) -> FactoryResult<ExecutionOutcome> {
            std::fs::write(req.worktree.join("work.txt"), "ok").unwrap();
            Ok(ok_impl())
        }
        async fn review(
            &self,
            _req: AdvisorRequest,
            _log: Option<Arc<factory::log_reporter::LogReporter>>,
        ) -> FactoryResult<ExecutionOutcome> {
            Err(FactoryError::SandboxUnavailable {
                message: "test sandbox unavailable".to_string(),
            })
        }
    }
    let done = fixture
        .run_next(&store, Arc::new(NoSandboxReviewer))
        .await;
    assert_eq!(done.outcome.as_deref(), Some("ERROR"));
    assert_eq!(done.failure_stage, Some(Stage::Advisory));
    assert!(done.commit.is_none());
    assert!(Path::new(done.workspace_path.as_deref().unwrap()).join("worktree/work.txt").exists());
    let run = store.advisor_run_for_task(&task.id, 1).await.unwrap().unwrap();
    let reviews = store.advisor_reviews(run.id).await.unwrap();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].status, "error");
    assert_eq!(reviews[0].error_kind.as_deref(), Some("isolation_failure"));
}

// A6 interruption/resume keeps budgets and evidence without duplicate
// decisions or late publication; manual retry starts a fresh run; stale
// candidate content cannot authorize a commit.
#[tokio::test]
async fn a6_pause_resume_interrupts_review_and_preserves_budgets() {
    let _serial = SERIAL.lock().await;
    let fixture = Fixture::new();
    write_scripted_configs(&fixture, 5, 3, false, &["test -f work.txt"]);
    let store = fixture.init_store().await;
    let task = fixture.submit(&store, "Interrupt", "# Spec\nPause review.\n").await;
    let gate = ReviewGate::new(2);
    let counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = counter.clone();
    let executor = ScriptedAdvisorExecutor::with_gate(
        |req| {
            std::fs::write(req.worktree.join("work.txt"), "ok").unwrap();
            std::fs::write(
                req.worktree.join(format!("attempt{}.txt", req.attempt)),
                "work",
            )
            .unwrap();
            Ok(ok_impl())
        },
        move |req| {
            let call = counter_clone.fetch_add(1, Ordering::SeqCst) + 1;
            match call {
                1 => Ok(ok_output(&discovery(
                    "blockers",
                    vec![finding("Needs fix")],
                ))),
                2 => {
                    assert_eq!(req.mode, "verification");
                    Ok(ok_output(&verification(
                        "approve",
                        vec![decision("F1", true, "fixed")],
                        vec![],
                    )))
                }
                3 => Ok(ok_output(&verification(
                    "approve",
                    vec![decision("F1", true, "fixed after resume")],
                    vec![],
                ))),
                other => panic!("unexpected review call {other}"),
            }
        },
        gate.clone(),
    );
    let claimed = store.claim_next_task().await.unwrap().unwrap();
    let orchestrator = Arc::new(Orchestrator::new(
        store.clone(),
        Git::new(),
        executor.clone(),
    ));
    let handle = tokio::spawn(async move { orchestrator.run_task(claimed).await });
    tokio::time::timeout(Duration::from_secs(10), gate.started.notified())
        .await
        .expect("review invocation did not start");
    lifecycle::pause(&store, &task.id).await.unwrap();
    gate.release.notify_one();
    tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("pipeline did not stop")
        .unwrap()
        .unwrap();
    let paused = store.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(paused.state, TaskState::Paused);
    assert!(paused.commit.is_none());
    let run = store.advisor_run_for_task(&task.id, 1).await.unwrap().unwrap();
    let reviews = store.advisor_reviews(run.id).await.unwrap();
    assert_eq!(
        reviews.iter().filter(|r| r.status == "completed").count(),
        1,
        "only discovery completed before interruption"
    );
    assert_eq!(
        reviews.iter().filter(|r| r.status == "interrupted").count(),
        1,
        "interrupted verification invocation recorded separately"
    );
    assert_eq!(
        store.advisor_completed_round_count(run.id).await.unwrap(),
        1
    );
    assert!(store.advisor_findings(run.id).await.unwrap().iter().all(|f| f.status == "open"));
    assert!(store.advisor_decisions(run.id).await.unwrap().is_empty());

    // Resume: same run and budgets, no duplicate decisions, fresh verification.
    lifecycle::resume(&store, &task.id).await.unwrap();
    let resumed = fixture
        .run_next(&store, executor.clone())
        .await;
    assert_eq!(resumed.outcome.as_deref(), Some("SUCCEEDED"), "{:?}", resumed.failure_detail);
    assert_eq!(resumed.attempts_used, 2, "resuming retained the execution budget");
    let run = store.advisor_run_for_task(&task.id, 1).await.unwrap().unwrap();
    let reviews = store.advisor_reviews(run.id).await.unwrap();
    let completed: Vec<_> = reviews.iter().filter(|r| r.status == "completed").collect();
    assert_eq!(completed.len(), 2);
    assert_eq!(completed[0].round_number, 1);
    assert_eq!(completed[0].mode, "discovery");
    assert_eq!(completed[1].round_number, 2);
    assert_eq!(completed[1].mode, "verification");
    let decisions = store.advisor_decisions(run.id).await.unwrap();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0].finding_key, "F1");
    assert_eq!(decisions[0].round_number, 2);
    let findings = store.advisor_findings(run.id).await.unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].status, "resolved");
    // Interrupted attempt 2 was never persisted, so resume reruns attempt 2
    // (same budget position) but never resets to attempt 1 or a new run.
    let attempts: Vec<u32> = executor.impl_calls().iter().map(|c| c.attempt).collect();
    assert_eq!(attempts, vec![1, 2, 2]);
    assert_eq!(resumed.commit.is_some(), true);
}

#[tokio::test]
async fn a6_manual_retry_starts_fresh_run_and_stale_candidate_is_refused() {
    let _serial = SERIAL.lock().await;
    // Manual retry of a failed task starts a fresh advisor run while
    // preserving prior run history.
    let fixture = Fixture::new();
    write_scripted_configs(&fixture, 3, 3, false, &["test -f work.txt"]);
    let store = fixture.init_store().await;
    let task = fixture.submit(&store, "Retry", "# Spec\nRetry run.\n").await;
    let counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = counter.clone();
    let executor = ScriptedAdvisorExecutor::new(
        |req| {
            std::fs::write(req.worktree.join("work.txt"), "ok").unwrap();
            Ok(ok_impl())
        },
        move |_req| {
            let call = counter_clone.fetch_add(1, Ordering::SeqCst) + 1;
            if call == 1 {
                Ok(ok_output("definitely not valid json"))
            } else {
                Ok(ok_output(&discovery("approve", vec![])))
            }
        },
    );
    let failed = fixture.run_next(&store, executor.clone()).await;
    assert_eq!(failed.outcome.as_deref(), Some("ERROR"));
    assert_eq!(failed.failure_stage, Some(Stage::Advisory));
    lifecycle::retry(&store, &task.id).await.unwrap();
    let done = fixture.run_next(&store, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"), "{:?}", done.failure_detail);
    let summaries = store.advisor_summaries(&task.id).await.unwrap();
    assert_eq!(summaries.len(), 2, "prior run history preserved");
    assert_eq!(summaries[0].run_number, 1);
    assert_eq!(summaries[0].status, "ERROR");
    assert_eq!(summaries[1].run_number, 2);
    assert_eq!(summaries[1].status, "APPROVED");
    let run1 = store.advisor_run_for_task(&task.id, 1).await.unwrap().unwrap();
    let run2 = store.advisor_run_for_task(&task.id, 2).await.unwrap().unwrap();
    assert_ne!(run1.run_uid, run2.run_uid);
    assert_eq!(store.advisor_reviews(run1.id).await.unwrap().len(), 1);
    let run2_reviews = store.advisor_reviews(run2.id).await.unwrap();
    assert_eq!(run2_reviews.len(), 1);
    assert_eq!(run2_reviews[0].round_number, 1);
    assert_eq!(run2_reviews[0].status, "completed");

    // Candidate content changed after advisory review: stale approval is
    // refused and no commit is created.
    let fixture = Fixture::new();
    write_scripted_configs(&fixture, 3, 3, false, &["test -f work.txt"]);
    let store = fixture.init_store().await;
    fixture.submit(&store, "Stale", "# Spec\nStale candidate.\n").await;
    let executor = ScriptedAdvisorExecutor::new(
        |req| {
            std::fs::write(req.worktree.join("work.txt"), "ok").unwrap();
            Ok(ok_impl())
        },
        |req| {
            // Mutate the candidate after capture, while returning approval.
            std::fs::write(req.worktree.join("late-change.txt"), "changed after review").unwrap();
            Ok(ok_output(&discovery("approve", vec![])))
        },
    );
    let done = fixture.run_next(&store, executor.clone()).await;
    assert_eq!(done.outcome.as_deref(), Some("ERROR"));
    assert_eq!(done.failure_stage, Some(Stage::Advisory));
    assert!(done.commit.is_none(), "stale approval must not commit");
    assert!(done
        .failure_detail
        .as_deref()
        .unwrap()
        .contains("candidate content changed after advisory review"));
    let ws = PathBuf::from(done.workspace_path.as_ref().unwrap());
    assert!(ws.join("worktree/late-change.txt").exists());
    assert_eq!(
        git(
            &fixture.repo,
            &["rev-list", "--count", "main..factory/TASK-001-stale"]
        ),
        "0"
    );
}
