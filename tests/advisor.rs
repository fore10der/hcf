#![cfg(any(target_os = "macos", target_os = "linux"))]

//! Advisor review coverage: configuration resolution, read-only sandbox
//! isolation, discovery/verification memory, budgets, exhaustion/error
//! decisions, durable records, interruption, retry and stale-candidate
//! protection.

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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

    async fn reopen_store(&self) -> Store {
        Store::open(&self.db)
            .await
            .unwrap()
            .with_machine_config_path(&self.machine)
            .with_credentials(Arc::new(NoCreds))
    }

    fn cli(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_factory"))
            .current_dir(&self.repo)
            .env("FACTORY_HOME", &self.tmp)
            .args(args)
            .output()
            .unwrap()
    }

    fn cli_json(&self, args: &[&str]) -> serde_json::Value {
        let out = self.cli(args);
        assert!(
            out.status.success(),
            "factory {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "invalid JSON from factory {:?}: {e}\n{}",
                args,
                String::from_utf8_lossy(&out.stdout)
            )
        })
    }

    fn mcp_calls(&self, calls: &[(&str, serde_json::Value)]) -> Vec<serde_json::Value> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_factory"))
            .current_dir(&self.repo)
            .env("FACTORY_HOME", &self.tmp)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        {
            let stdin = child.stdin.as_mut().unwrap();
            writeln!(
                stdin,
                "{}",
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {},
                        "clientInfo": {"name": "advisor-test", "version": "1"}
                    }
                })
            )
            .unwrap();
            writeln!(
                stdin,
                "{}",
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/initialized",
                    "params": {}
                })
            )
            .unwrap();
            for (index, (name, arguments)) in calls.iter().enumerate() {
                let id = index as i64 + 2;
                writeln!(
                    stdin,
                    "{}",
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "method": "tools/call",
                        "params": {"name": name, "arguments": arguments}
                    })
                )
                .unwrap();
            }
            stdin.flush().unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "mcp exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let mut responses = std::collections::HashMap::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
                if let Some(id) = value.get("id").and_then(|v| v.as_i64()) {
                    responses.insert(id, value);
                }
            }
        }
        (0..calls.len())
            .map(|index| {
                let id = index as i64 + 2;
                responses
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| panic!("missing MCP response id {id}"))
            })
            .collect()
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

fn mcp_tool_json(response: &serde_json::Value) -> serde_json::Value {
    if let Some(structured) = response
        .get("result")
        .and_then(|result| result.get("structuredContent"))
    {
        if !structured.is_null() {
            return structured.clone();
        }
    }
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("missing MCP tool content: {response}"));
    serde_json::from_str(text).unwrap_or_else(|e| panic!("invalid MCP tool JSON {text}: {e}"))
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
    let paused_report = fixture.cli_json(&["advisory", &task.id, "--round", "2", "--json"]);
    assert_eq!(paused_report["rounds"].as_array().unwrap().len(), 1);
    assert_eq!(paused_report["rounds"][0]["status"], "interrupted");
    assert_eq!(paused_report["rounds"][0]["valid"], false);
    assert_eq!(paused_report["rounds"][0]["error_kind"], "interrupted");
    assert_eq!(paused_report["rounds"][0]["attempt_number"], 2);
    assert!(paused_report["rounds"][0]["decisions"]
        .as_array()
        .unwrap()
        .is_empty());
    let paused_unresolved =
        fixture.cli_json(&["advisory", &task.id, "--unresolved", "--json"]);
    assert_eq!(paused_unresolved["findings"].as_array().unwrap().len(), 1);
    assert_eq!(paused_unresolved["findings"][0]["id"], "F1");
    assert_eq!(paused_unresolved["findings"][0]["status"], "open");
    assert!(paused_unresolved["findings"][0]["evaluations"]
        .as_array()
        .unwrap()
        .is_empty());
    let paused_history = String::from_utf8_lossy(
        &fixture.cli(&["history", &task.id]).stdout,
    )
    .to_string();
    assert!(paused_history.contains("STATUS INTERRUPTED"), "{paused_history}");
    assert!(!paused_history.contains("verdict=approve"), "{paused_history}");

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
    let resumed_round2 = fixture.cli_json(&["advisory", &task.id, "--round", "2", "--json"]);
    let invocations = resumed_round2["rounds"].as_array().unwrap();
    assert_eq!(invocations.len(), 2, "interrupted and completed round 2 retained");
    assert_eq!(invocations[0]["invocation"], 1);
    assert_eq!(invocations[0]["status"], "interrupted");
    assert_eq!(invocations[0]["valid"], false);
    assert_eq!(invocations[1]["invocation"], 2);
    assert_eq!(invocations[1]["status"], "completed");
    assert_eq!(invocations[1]["valid"], true);
    assert_eq!(invocations[1]["verdict"], "approve");
    assert_eq!(invocations[1]["decisions"][0]["id"], "F1");
    assert_eq!(invocations[1]["decisions"][0]["decision"], "resolved");
    // The interrupted invocation has no fabricated decision history.
    assert!(invocations[0]["decisions"].as_array().unwrap().is_empty());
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

// A1: three blockers resolved over three rounds with one remaining blocker
// evaluated for a different documented reason each round, inspectable under
// both strict and non-strict settings.
#[tokio::test]
async fn a7_three_blockers_three_rounds_inspectable_both_strict_settings() {
    let _serial = SERIAL.lock().await;
    for strict in [false, true] {
        let fixture = Fixture::new();
        write_scripted_configs(&fixture, 3, 3, strict, &["test -f work.txt"]);
        let store = fixture.init_store().await;
        let task = fixture.submit(&store, "Inspect blockers", "# Spec\nThree findings.\n").await;
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        let executor = ScriptedAdvisorExecutor::new(
            |req| {
                std::fs::write(req.worktree.join("work.txt"), "ok").unwrap();
                Ok(ok_impl())
            },
            move |req| {
                let call = calls_clone.fetch_add(1, Ordering::SeqCst) + 1;
                let output = match call {
                    1 => {
                        assert_eq!(req.round, 1);
                        assert_eq!(req.mode, "discovery");
                        discovery(
                            "blockers",
                            vec![
                                finding("Statement one"),
                                finding("Statement two"),
                                finding("Statement three"),
                            ],
                        )
                    }
                    2 => {
                        assert_eq!(req.round, 2);
                        assert_eq!(req.mode, "verification");
                        verification(
                            "blockers",
                            vec![
                                decision("F1", true, "F1 fixed in repair after round 1"),
                                decision("F2", false, "F2 reason: documented cause in round 2"),
                                decision("F3", true, "F3 fixed in repair after round 1"),
                            ],
                            vec![],
                        )
                    }
                    3 => {
                        assert_eq!(req.round, 3);
                        assert_eq!(req.mode, "verification");
                        verification(
                            "blockers",
                            vec![decision(
                                "F2",
                                false,
                                "F2 reason: different documented cause in round 3",
                            )],
                            vec![],
                        )
                    }
                    other => panic!("unexpected review call {other}"),
                };
                Ok(ok_output(&output))
            },
        );
        let done = fixture.run_next(&store, executor).await;
        if strict {
            assert_eq!(done.outcome.as_deref(), Some("EXHAUSTED"));
            assert_eq!(done.failure_stage, Some(Stage::Advisory));
            assert!(done.commit.is_none());
        } else {
            assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
            assert!(done.commit.is_some());
        }
        let expected_outcome = if strict {
            "strict_exhaustion"
        } else {
            "advisory_warnings"
        };
        let summary = store.advisor_summary(&task.id).await.unwrap().unwrap();
        assert_eq!(summary.status, "EXHAUSTED");
        assert_eq!(summary.review_outcome, expected_outcome);
        assert_eq!(summary.strict, strict);
        assert_eq!(summary.reviewer.as_deref(), Some("review"));
        assert_eq!(summary.used_rounds, 3);
        assert_eq!(summary.allowed_rounds, 3);
        assert!(summary.duration_seconds.is_some());
        assert_eq!(summary.finding_counts.total, 3);
        assert_eq!(summary.finding_counts.open, 1);
        assert_eq!(summary.finding_counts.resolved, 2);
        assert_eq!(summary.candidate_identity.as_deref().map(str::len), Some(32));
        assert_eq!(summary.unresolved.len(), 1);
        let remaining = &summary.unresolved[0];
        assert_eq!(remaining.id, "F2");
        assert_eq!(remaining.statement, "Statement two");
        assert_eq!(remaining.location.as_deref(), Some("work.txt:1"));
        assert!(remaining.requirement.contains("Statement two"));
        assert_eq!(
            remaining.reason,
            "F2 reason: different documented cause in round 3"
        );
        assert_eq!(remaining.discovered_round, 1);
        assert_eq!(remaining.open_rounds, 3);

        // CLI JSON default history.
        let report = fixture.cli_json(&["advisory", &task.id, "--json"]);
        assert_eq!(report["recorded"], true);
        assert_eq!(report["legacy"], false);
        assert_eq!(report["available_runs"], serde_json::json!([1]));
        assert_eq!(report["run"]["review_outcome"], expected_outcome);
        assert_eq!(report["run"]["strict"], strict);
        assert_eq!(report["run"]["reviewer"], "review");
        assert_eq!(report["run"]["used_rounds"], 3);
        assert_eq!(report["run"]["allowed_rounds"], 3);
        assert_eq!(report["run"]["finding_counts"]["open"], 1);
        assert_eq!(report["run"]["finding_counts"]["resolved"], 2);
        assert_eq!(report["run"]["unresolved"][0]["id"], "F2");
        assert_eq!(report["rounds"].as_array().unwrap().len(), 3);
        assert_eq!(report["rounds"][0]["mode"], "discovery");
        assert_eq!(report["rounds"][0]["attempt_number"], 1);
        assert_eq!(report["rounds"][0]["valid"], true);
        assert_eq!(report["rounds"][0]["verdict"], "blockers");
        assert_eq!(report["rounds"][1]["mode"], "verification");
        assert_eq!(report["rounds"][1]["attempt_number"], 2);
        assert_eq!(report["rounds"][2]["attempt_number"], 3);
        assert_eq!(report["findings"].as_array().unwrap().len(), 3);

        // Unresolved view: only F2 with both earlier evaluations intact.
        let unresolved =
            fixture.cli_json(&["advisory", &task.id, "--unresolved", "--json"]);
        let findings = unresolved["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0]["id"], "F2");
        assert_eq!(findings[0]["statement"], "Statement two");
        assert_eq!(findings[0]["status"], "open");
        assert_eq!(findings[0]["open_rounds"], 3);
        assert_eq!(findings[0]["evaluations"].as_array().unwrap().len(), 2);
        assert_eq!(findings[0]["evaluations"][0]["round_number"], 2);
        assert_eq!(
            findings[0]["evaluations"][0]["reason"],
            "F2 reason: documented cause in round 2"
        );
        assert_eq!(findings[0]["evaluations"][1]["round_number"], 3);
        assert_eq!(
            findings[0]["evaluations"][1]["reason"],
            "F2 reason: different documented cause in round 3"
        );
        assert!(findings[0]["evaluations"][0]["candidate_identity"]
            .as_str()
            .unwrap()
            .len()
            == 32);

        // Finding detail preserves original statement, evidence, repairs and
        // execution summaries plus final disposition.
        let detail = fixture.cli_json(&["advisory", &task.id, "--finding", "F2", "--json"]);
        let finding = &detail["findings"][0];
        assert_eq!(finding["id"], "F2");
        assert_eq!(finding["statement"], "Statement two");
        assert!(finding["requirement"]
            .as_str()
            .unwrap()
            .contains("Statement two"));
        assert!(finding["evidence"]
            .as_str()
            .unwrap()
            .contains("Statement two"));
        assert!(finding["expected"]
            .as_str()
            .unwrap()
            .contains("Statement two"));
        assert_eq!(finding["location"], "work.txt:1");
        assert_eq!(finding["status"], "open");
        assert!(finding["first_candidate_identity"].is_string());
        let repairs = finding["repairs"].as_array().unwrap();
        assert_eq!(repairs.len(), 2, "repairs after rounds 1 and 2: {repairs:?}");
        assert_eq!(repairs[0]["round_number"], 1);
        assert_eq!(repairs[0]["attempt_number"], 2);
        assert!(repairs[0]["instructions"]
            .as_str()
            .unwrap()
            .contains("Statement two"));
        assert_eq!(repairs[0]["execution"]["attempt_outcome"], "FAILED");
        assert_eq!(repairs[0]["execution"]["validation_verdict"], "PASS");
        assert_eq!(repairs[1]["round_number"], 2);
        assert_eq!(repairs[1]["attempt_number"], 3);
        assert_eq!(
            repairs[1]["execution"]["attempt_outcome"],
            if strict { "EXHAUSTED" } else { "SUCCEEDED" }
        );
        assert_eq!(repairs[1]["execution"]["validation_verdict"], "PASS");
        assert_eq!(finding["evaluations"][0]["decision"], "unresolved");
        assert_eq!(finding["evaluations"][1]["decision"], "unresolved");

        // Round 2 view shows the historical decisions made in that round.
        let round2 = fixture.cli_json(&["advisory", &task.id, "--round", "2", "--json"]);
        assert_eq!(round2["rounds"].as_array().unwrap().len(), 1);
        let round = &round2["rounds"][0];
        assert_eq!(round["round_number"], 2);
        assert_eq!(round["attempt_number"], 2);
        assert_eq!(round["valid"], true);
        assert_eq!(round["decisions"].as_array().unwrap().len(), 3);
        let decisions = round["decisions"].as_array().unwrap();
        assert_eq!(decisions[0]["id"], "F1");
        assert_eq!(decisions[0]["decision"], "resolved");
        assert_eq!(decisions[1]["id"], "F2");
        assert_eq!(decisions[1]["decision"], "unresolved");
        assert_eq!(
            decisions[1]["reason"],
            "F2 reason: documented cause in round 2"
        );
        assert_eq!(decisions[2]["id"], "F3");
        assert_eq!(decisions[2]["decision"], "resolved");

        // Show and history expose the same classification and chronology.
        let shown = fixture.cli_json(&["show", &task.id, "--json"]);
        assert_eq!(shown["advisory_recorded"], true);
        assert_eq!(shown["advisory"]["review_outcome"], expected_outcome);
        assert_eq!(shown["advisory"]["strict"], strict);
        assert_eq!(shown["advisory"]["unresolved"][0]["id"], "F2");
        assert_eq!(
            shown["advisory"]["unresolved"][0]["reason"],
            "F2 reason: different documented cause in round 3"
        );
        assert_eq!(shown["advisor_runs"].as_array().unwrap().len(), 1);
        let show_text = String::from_utf8_lossy(&fixture.cli(&["show", &task.id]).stdout).to_string();
        assert!(
            show_text.contains(if strict {
                "strict exhaustion"
            } else {
                "completed with advisory warnings"
            }),
            "{show_text}"
        );
        assert!(show_text.contains("F2: Statement two"), "{show_text}");
        assert!(show_text.contains("different documented cause in round 3"), "{show_text}");
        let history = fixture.cli_json(&["history", &task.id, "--json"]);
        assert_eq!(history["advisor_runs"].as_array().unwrap().len(), 1);
        assert_eq!(history["advisor_runs"][0]["rounds"].as_array().unwrap().len(), 3);
        let history_text = String::from_utf8_lossy(&fixture.cli(&["history", &task.id]).stdout).to_string();
        assert!(history_text.contains("advisor run 1"), "{history_text}");
        assert!(history_text.contains("round 2"), "{history_text}");
        assert!(history_text.contains("resolved F1"), "{history_text}");
        assert!(history_text.contains("unresolved F2"), "{history_text}");
        let advisory_text =
            String::from_utf8_lossy(&fixture.cli(&["advisory", &task.id]).stdout).to_string();
        assert!(advisory_text.contains("Statement two"), "{advisory_text}");
        assert!(advisory_text.contains("round 3"), "{advisory_text}");

        // MCP exposes the same summary, admission of records, and detailed history.
        let mcp = fixture.mcp_calls(&[
            ("get_task", serde_json::json!({"task_id": &task.id})),
            (
                "get_task_advisory",
                serde_json::json!({"task_id": &task.id, "unresolved": true}),
            ),
        ]);
        let detail_json = mcp_tool_json(&mcp[0]);
        assert_eq!(detail_json["advisory_recorded"], true);
        assert_eq!(detail_json["advisory"]["review_outcome"], expected_outcome);
        assert_eq!(detail_json["advisory"]["unresolved"][0]["id"], "F2");
        assert_eq!(detail_json["advisory"]["finding_counts"]["open"], 1);
        let mcp_advisory = mcp_tool_json(&mcp[1]);
        assert_eq!(mcp_advisory["recorded"], true);
        assert_eq!(mcp_advisory["run"]["review_outcome"], expected_outcome);
        assert_eq!(mcp_advisory["findings"].as_array().unwrap().len(), 1);
        assert_eq!(mcp_advisory["findings"][0]["id"], "F2");
        assert_eq!(
            mcp_advisory["findings"][0]["evaluations"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }
}

// A3: manual retry reuses round 1 and F1 in a new run without cross-run
// attribution; disabled review, legacy task, invalid output and missing
// selectors are never reported as approval.
#[tokio::test]
async fn a7_retry_runs_disambiguation_skipped_legacy_and_invalid_records() {
    let _serial = SERIAL.lock().await;
    // Retry run 1 / run 2 reuse round 1 and finding key F1.
    let fixture = Fixture::new();
    write_scripted_configs(&fixture, 1, 1, true, &["test -f work.txt"]);
    let store = fixture.init_store().await;
    let task = fixture.submit(&store, "Retry inspection", "# Spec\nRetry runs.\n").await;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = calls.clone();
    let executor = ScriptedAdvisorExecutor::new(
        |req| {
            std::fs::write(req.worktree.join("work.txt"), "ok").unwrap();
            Ok(ok_impl())
        },
        move |_req| {
            let call = calls_clone.fetch_add(1, Ordering::SeqCst) + 1;
            let statement = if call == 1 {
                "First run statement"
            } else {
                "Second run statement"
            };
            Ok(ok_output(&discovery("blockers", vec![finding(statement)])))
        },
    );
    let first = fixture.run_next(&store, executor.clone()).await;
    assert_eq!(first.outcome.as_deref(), Some("EXHAUSTED"));
    lifecycle::retry(&store, &task.id).await.unwrap();
    let second = fixture.run_next(&store, executor.clone()).await;
    assert_eq!(second.outcome.as_deref(), Some("EXHAUSTED"));
    drop(store);
    let reopened = fixture.reopen_store().await;
    let summaries = reopened.advisor_summaries(&task.id).await.unwrap();
    assert_eq!(summaries.len(), 2);
    assert_eq!(summaries[0].run_number, 1);
    assert_eq!(summaries[1].run_number, 2);

    let latest = fixture.cli_json(&["advisory", &task.id, "--json"]);
    assert_eq!(latest["run"]["run_number"], 2);
    assert_eq!(latest["available_runs"], serde_json::json!([1, 2]));
    assert_eq!(latest["findings"][0]["statement"], "Second run statement");

    let run1 = fixture.cli_json(&["advisory", &task.id, "--run", "1", "--finding", "F1", "--json"]);
    assert_eq!(run1["run"]["run_number"], 1);
    assert_eq!(run1["findings"].as_array().unwrap().len(), 1);
    assert_eq!(run1["findings"][0]["id"], "F1");
    assert_eq!(run1["findings"][0]["statement"], "First run statement");
    assert!(run1["findings"][0]["evaluations"].as_array().unwrap().is_empty());
    let run1_text = String::from_utf8_lossy(
        &fixture
            .cli(&["advisory", &task.id, "--run", "1", "--finding", "F1", "--json"])
            .stdout,
    )
    .to_string();
    assert!(!run1_text.contains("Second run"), "{run1_text}");
    let run2_text = String::from_utf8_lossy(
        &fixture
            .cli(&["advisory", &task.id, "--run", "2", "--finding", "F1", "--json"])
            .stdout,
    )
    .to_string();
    assert!(!run2_text.contains("First run"), "{run2_text}");
    assert!(run2_text.contains("Second run statement"), "{run2_text}");

    let round1_run1 = fixture.cli_json(&["advisory", &task.id, "--run", "1", "--round", "1", "--json"]);
    assert_eq!(round1_run1["rounds"].as_array().unwrap().len(), 1);
    assert_eq!(round1_run1["findings"][0]["statement"], "First run statement");
    let round1_run2 = fixture.cli_json(&["advisory", &task.id, "--run", "2", "--round", "1", "--json"]);
    assert_eq!(round1_run2["findings"][0]["statement"], "Second run statement");

    let missing_run = fixture.cli(&["advisory", &task.id, "--run", "9", "--json"]);
    assert_eq!(missing_run.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&missing_run.stderr);
    assert!(stderr.contains("not an approval"), "{stderr}");
    assert!(stderr.contains("available runs: 1, 2"), "{stderr}");
    let missing_finding = fixture.cli(&["advisory", &task.id, "--finding", "F9", "--json"]);
    assert_eq!(missing_finding.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&missing_finding.stderr);
    assert!(stderr.contains("no finding 'F9'"), "{stderr}");
    assert!(stderr.contains("not an approval"), "{stderr}");
    let missing_round = fixture.cli(&["advisory", &task.id, "--round", "7", "--json"]);
    assert_eq!(missing_round.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&missing_round.stderr);
    assert!(stderr.contains("no review round 7"), "{stderr}");
    assert!(stderr.contains("not an approval"), "{stderr}");

    // Disabled review: zero rounds, explicit skipped state.
    let skipped_fixture = Fixture::new();
    let impl_script = skipped_fixture.script(
        "skipped-impl.sh",
        "#!/bin/sh\ncat >/dev/null\necho worked > work.txt\n",
    );
    let review_script = skipped_fixture.script(
        "never-review.sh",
        "#!/bin/sh\nexit 9\n",
    );
    let review_command = Fixture::command(&review_script);
    write_real_configs(
        &skipped_fixture,
        &impl_script,
        &review_command,
        10,
        &["test -f work.txt"],
        "[advisor]\nenabled = false\n",
        "",
    );
    let skipped_store = skipped_fixture.init_store().await;
    let skipped_task = skipped_fixture
        .submit(&skipped_store, "Skipped", "# Spec\nSkipped review.\n")
        .await;
    let skipped_done = skipped_fixture
        .run_next(&skipped_store, Arc::new(skipped_fixture.executor()))
        .await;
    assert_eq!(skipped_done.outcome.as_deref(), Some("SUCCEEDED"));
    let skipped_report = skipped_fixture.cli_json(&["advisory", &skipped_task.id, "--json"]);
    assert_eq!(skipped_report["recorded"], true);
    assert_eq!(skipped_report["run"]["status"], "SKIPPED");
    assert_eq!(skipped_report["run"]["review_outcome"], "skipped");
    assert_eq!(skipped_report["run"]["used_rounds"], 0);
    assert_eq!(skipped_report["run"]["allowed_rounds"], 0);
    assert!(skipped_report["rounds"].as_array().unwrap().is_empty());
    assert!(skipped_report["findings"].as_array().unwrap().is_empty());
    assert!(skipped_report["note"]
        .as_str()
        .unwrap()
        .contains("not an approval"));
    let skipped_show =
        String::from_utf8_lossy(&skipped_fixture.cli(&["show", &skipped_task.id]).stdout).to_string();
    assert!(skipped_show.contains("skipped review"), "{skipped_show}");
    let skipped_logs_out = skipped_fixture.cli(&[
        "logs",
        &skipped_task.id,
        "--role",
        "advisor",
        "--json",
    ]);
    assert!(skipped_logs_out.status.success());
    let skipped_logs: serde_json::Value =
        serde_json::from_slice(&skipped_logs_out.stdout).unwrap();
    let skipped_events = skipped_logs.as_array().unwrap();
    assert!(skipped_events
        .iter()
        .any(|event| event["kind"] == "review_skipped" && event["run"] == 1));
    assert!(!skipped_events
        .iter()
        .any(|event| event["kind"] == "review_started"));
    assert!(skipped_events.iter().all(|event| event["round"].is_null()));

    // Legacy task without any Advisor record stays distinguishable.
    let legacy_fixture = Fixture::new();
    write_scripted_configs(&legacy_fixture, 1, 1, false, &["test -f work.txt"]);
    let legacy_store = legacy_fixture.init_store().await;
    let legacy_task = legacy_fixture
        .submit(&legacy_store, "Legacy", "# Spec\nLegacy task.\n")
        .await;
    let legacy_report = legacy_fixture.cli_json(&["advisory", &legacy_task.id, "--json"]);
    assert_eq!(legacy_report["recorded"], false);
    assert_eq!(legacy_report["legacy"], true);
    assert!(legacy_report["run"].is_null());
    assert!(legacy_report["rounds"].as_array().unwrap().is_empty());
    assert!(legacy_report["note"]
        .as_str()
        .unwrap()
        .contains("not an approval"));
    let legacy_show = legacy_fixture.cli_json(&["show", &legacy_task.id, "--json"]);
    assert_eq!(legacy_show["advisory_recorded"], false);
    assert!(legacy_show["advisory"].is_null());
    let legacy_show_text =
        String::from_utf8_lossy(&legacy_fixture.cli(&["show", &legacy_task.id]).stdout).to_string();
    assert!(legacy_show_text.contains("not recorded"), "{legacy_show_text}");
    let legacy_history_text = String::from_utf8_lossy(
        &legacy_fixture.cli(&["history", &legacy_task.id]).stdout,
    )
    .to_string();
    assert!(legacy_history_text.contains("not recorded"), "{legacy_history_text}");

    // Invalid reviewer output is recorded as an error, not a valid decision.
    let invalid_fixture = Fixture::new();
    write_scripted_configs(&invalid_fixture, 1, 1, false, &["test -f work.txt"]);
    let invalid_store = invalid_fixture.init_store().await;
    let invalid_task = invalid_fixture
        .submit(&invalid_store, "Invalid", "# Spec\nInvalid output.\n")
        .await;
    let invalid_executor = ScriptedAdvisorExecutor::new(
        |req| {
            std::fs::write(req.worktree.join("work.txt"), "ok").unwrap();
            Ok(ok_impl())
        },
        |_req| Ok(ok_output("definitely not json")),
    );
    let invalid_done = invalid_fixture
        .run_next(&invalid_store, invalid_executor)
        .await;
    assert_eq!(invalid_done.outcome.as_deref(), Some("ERROR"));
    let invalid_report = invalid_fixture.cli_json(&["advisory", &invalid_task.id, "--json"]);
    assert_eq!(invalid_report["recorded"], true);
    assert_eq!(invalid_report["run"]["review_outcome"], "execution_failure");
    assert_eq!(invalid_report["rounds"].as_array().unwrap().len(), 1);
    assert_eq!(invalid_report["rounds"][0]["valid"], false);
    assert_eq!(invalid_report["rounds"][0]["status"], "error");
    assert_eq!(invalid_report["rounds"][0]["error_kind"], "invalid_response");
    assert!(invalid_report["rounds"][0]["decisions"]
        .as_array()
        .unwrap()
        .is_empty());
    let invalid_history = String::from_utf8_lossy(
        &invalid_fixture.cli(&["history", &invalid_task.id]).stdout,
    )
    .to_string();
    assert!(
        invalid_history.contains("invalid/failed invocation"),
        "{invalid_history}"
    );
}

// A4: synthetic secrets in reasons and reviewer process errors stay redacted
// across stored events, CLI, JSON and MCP; repeated inspection is read-only.
#[tokio::test]
async fn a7_redaction_and_read_only_inspection_for_reasons_and_process_errors() {
    let _serial = SERIAL.lock().await;
    let secret = "advisor-inspection-secret-54321";
    let fixture = Fixture::new();
    let impl_script = fixture.script(
        "redact-impl.sh",
        "#!/bin/sh\ncat >/dev/null\necho candidate > work.txt\n",
    );
    let review_script = fixture.script(
        "redact-review.sh",
        r#"#!/bin/sh
if [ "$FACTORY_ADVISOR_MODE" = "discovery" ]; then
  printf '{"verdict":"blockers","findings":[{"basis":"requirement","statement":"Guarded statement","requirement":"Req 1","evidence":"candidate misses guard","location":"work.txt:1","consequence":"unsafe","expected":"guard present"}]}'
else
  printf '{"verdict":"blockers","decisions":[{"id":"F1","decision":"unresolved","reason":"still broken: %s"}],"regressions":[]}' "$FACTORY_ADVISOR_SECRET"
fi
"#,
    );
    let review_command = Fixture::command(&review_script);
    write_real_configs(
        &fixture,
        &impl_script,
        &review_command,
        10,
        &["test -f work.txt"],
        "[advisor]\nexecutor = \"review\"\nmax_rounds = 2\nstrict = false\n",
        "[secrets]\nbackend = \"env\"\ninject = [\"FACTORY_ADVISOR_SECRET\"]\n",
    );
    let store = fixture.init_store().await;
    let task = fixture.submit(&store, "Redacted reason", "# Spec\nRedaction.\n").await;
    let executor = Arc::new(fixture.executor_with_secret("FACTORY_ADVISOR_SECRET", secret));
    let done = fixture.run_next(&store, executor).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"), "{:?}", done.failure_detail);
    let summary = store.advisor_summary(&task.id).await.unwrap().unwrap();
    assert_eq!(summary.review_outcome, "advisory_warnings");
    assert_eq!(summary.unresolved[0].id, "F1");
    assert!(!summary.unresolved[0].reason.contains(secret));
    assert!(summary.unresolved[0].reason.contains("[REDACTED]"));

    let events = store
        .query_task_logs(&task.id, &factory::log_event::LogQuery::default())
        .await
        .unwrap();
    let serialized_events = events
        .iter()
        .map(|event| event.payload.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!serialized_events.contains(secret), "{serialized_events}");
    assert!(serialized_events.contains("[REDACTED]"), "{serialized_events}");
    assert!(events
        .iter()
        .any(|event| event.kind == factory::log_event::LogKind::FindingRejected
            && event.payload["id"] == "F1"
            && event.payload["reason"]
                .as_str()
                .unwrap()
                .contains("[REDACTED]")));

    let advisory_json = fixture.cli(&["advisory", &task.id, "--finding", "F1", "--json"]);
    assert!(advisory_json.status.success());
    let advisory_text = String::from_utf8_lossy(&advisory_json.stdout);
    assert!(!advisory_text.contains(secret), "{advisory_text}");
    assert!(advisory_text.contains("[REDACTED]"), "{advisory_text}");
    assert!(advisory_text.contains("F1"), "{advisory_text}");
    let history = String::from_utf8_lossy(&fixture.cli(&["history", &task.id]).stdout).to_string();
    assert!(!history.contains(secret), "{history}");
    let logs_json = String::from_utf8_lossy(
        &fixture.cli(&["logs", &task.id, "--json"]).stdout,
    )
    .to_string();
    assert!(!logs_json.contains(secret), "{logs_json}");

    let responses = fixture.mcp_calls(&[
        (
            "get_task_advisory",
            serde_json::json!({"task_id": &task.id, "finding": "F1"}),
        ),
        (
            "get_task_logs",
            serde_json::json!({"task_id": &task.id, "role": "advisor", "round": 2}),
        ),
    ]);
    let advisory_mcp = mcp_tool_json(&responses[0]);
    let advisory_mcp_text = advisory_mcp.to_string();
    assert!(!advisory_mcp_text.contains(secret), "{advisory_mcp_text}");
    assert!(advisory_mcp_text.contains("[REDACTED]"), "{advisory_mcp_text}");
    assert_eq!(advisory_mcp["findings"][0]["id"], "F1");
    assert_eq!(
        advisory_mcp["findings"][0]["statement"],
        "Guarded statement"
    );
    let logs_mcp_text = responses[1].to_string();
    assert!(!logs_mcp_text.contains(secret), "{logs_mcp_text}");
    let logs_mcp = mcp_tool_json(&responses[1]);
    assert!(!logs_mcp["events"].as_array().unwrap().is_empty());
    assert!(logs_mcp["events"]
        .as_array()
        .unwrap()
        .iter()
        .all(|event| event["role"] == "advisor" && event["round"] == 2));

    // Repeated read-only inspection leaves task state and counters unchanged.
    let run = store.advisor_run_for_task(&task.id, 1).await.unwrap().unwrap();
    let before_task = store.get_task(&task.id).await.unwrap().unwrap();
    let before_summary = store.advisor_summary(&task.id).await.unwrap().unwrap();
    let before_events = store.task_events(&task.id).await.unwrap();
    let before_attempts = store.task_attempts(&task.id).await.unwrap();
    let before_log_seq = store.max_log_seq(&task.id).await.unwrap();
    let before_reviews = store.advisor_reviews(run.id).await.unwrap();
    let before_findings = store.advisor_findings(run.id).await.unwrap();
    let before_decisions = store.advisor_decisions(run.id).await.unwrap();
    let before_repairs = store.advisor_repairs(run.id).await.unwrap();
    for _ in 0..3 {
        assert!(fixture.cli(&["advisory", &task.id]).status.success());
        assert!(fixture
            .cli(&["advisory", &task.id, "--unresolved", "--json"])
            .status
            .success());
        assert!(fixture.cli(&["show", &task.id, "--json"]).status.success());
        assert!(fixture.cli(&["history", &task.id]).status.success());
        assert!(fixture.cli(&["logs", &task.id]).status.success());
    }
    let after = fixture.reopen_store().await;
    let after_task = after.get_task(&task.id).await.unwrap().unwrap();
    assert_eq!(after_task.state, before_task.state);
    assert_eq!(after_task.outcome, before_task.outcome);
    assert_eq!(after_task.attempts_used, before_task.attempts_used);
    assert_eq!(after_task.max_attempts, before_task.max_attempts);
    assert_eq!(after_task.claim_generation, before_task.claim_generation);
    assert_eq!(after_task.branch, before_task.branch);
    assert_eq!(after_task.commit, before_task.commit);
    assert_eq!(after_task.finished_at, before_task.finished_at);
    let after_summary = after.advisor_summary(&task.id).await.unwrap().unwrap();
    assert_eq!(after_summary.status, before_summary.status);
    assert_eq!(after_summary.review_outcome, before_summary.review_outcome);
    assert_eq!(after_summary.used_rounds, before_summary.used_rounds);
    assert_eq!(after_summary.finding_counts.total, before_summary.finding_counts.total);
    assert_eq!(after_summary.unresolved[0].reason, before_summary.unresolved[0].reason);
    assert_eq!(after.advisor_reviews(run.id).await.unwrap().len(), before_reviews.len());
    assert_eq!(after.advisor_findings(run.id).await.unwrap().len(), before_findings.len());
    assert_eq!(after.advisor_decisions(run.id).await.unwrap().len(), before_decisions.len());
    assert_eq!(after.advisor_repairs(run.id).await.unwrap().len(), before_repairs.len());
    assert_eq!(after.task_events(&task.id).await.unwrap().len(), before_events.len());
    assert_eq!(after.task_attempts(&task.id).await.unwrap().len(), before_attempts.len());
    assert_eq!(after.max_log_seq(&task.id).await.unwrap(), before_log_seq);

    // Process error output containing the secret is also redacted.
    let error_fixture = Fixture::new();
    let error_impl = error_fixture.script(
        "error-impl.sh",
        "#!/bin/sh\ncat >/dev/null\necho candidate > work.txt\n",
    );
    let error_review = error_fixture.script(
        "error-review.sh",
        "#!/bin/sh\necho \"$FACTORY_ADVISOR_SECRET\"\nexit 7\n",
    );
    let error_review_command = Fixture::command(&error_review);
    write_real_configs(
        &error_fixture,
        &error_impl,
        &error_review_command,
        10,
        &["test -f work.txt"],
        "[advisor]\nexecutor = \"review\"\nmax_rounds = 1\nstrict = true\n",
        "[secrets]\nbackend = \"env\"\ninject = [\"FACTORY_ADVISOR_SECRET\"]\n",
    );
    let error_store = error_fixture.init_store().await;
    let error_task = error_fixture
        .submit(&error_store, "Redacted error", "# Spec\nError redaction.\n")
        .await;
    let error_executor =
        Arc::new(error_fixture.executor_with_secret("FACTORY_ADVISOR_SECRET", secret));
    let error_done = error_fixture.run_next(&error_store, error_executor).await;
    assert_eq!(error_done.outcome.as_deref(), Some("ERROR"));
    let error_summary = error_store.advisor_summary(&error_task.id).await.unwrap().unwrap();
    assert_eq!(error_summary.review_outcome, "execution_failure");
    assert!(!error_summary.error_detail.as_deref().unwrap().contains(secret));
    assert!(error_summary.error_detail.as_deref().unwrap().contains("[REDACTED]"));
    let error_events = error_store
        .query_task_logs(&error_task.id, &factory::log_event::LogQuery::default())
        .await
        .unwrap();
    let error_events_text = error_events
        .iter()
        .map(|event| event.payload.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!error_events_text.contains(secret), "{error_events_text}");
    assert!(error_events_text.contains("[REDACTED]"), "{error_events_text}");
    assert!(error_events.iter().any(|event| {
        event.kind == factory::log_event::LogKind::ReviewFailed
            && event.payload["error_kind"] == "process_failure"
            && event.payload["detail"].as_str().unwrap().contains("[REDACTED]")
    }));
    let error_json = error_fixture.cli(&["advisory", &error_task.id, "--json"]);
    assert!(error_json.status.success());
    let error_json_text = String::from_utf8_lossy(&error_json.stdout);
    assert!(!error_json_text.contains(secret), "{error_json_text}");
    assert!(error_json_text.contains("process_failure"), "{error_json_text}");
    assert!(error_json_text.contains("[REDACTED]"), "{error_json_text}");
    let error_mcp = mcp_tool_json(
        &error_fixture.mcp_calls(&[(
            "get_task_advisory",
            serde_json::json!({"task_id": &error_task.id}),
        )])[0],
    );
    let error_mcp_text = error_mcp.to_string();
    assert!(!error_mcp_text.contains(secret), "{error_mcp_text}");
    assert!(error_mcp_text.contains("[REDACTED]"), "{error_mcp_text}");
    assert_eq!(error_mcp["run"]["review_outcome"], "execution_failure");
}
