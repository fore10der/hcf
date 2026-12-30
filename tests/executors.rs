#![cfg(any(target_os = "macos", target_os = "linux"))]

//! Named executor integration coverage: configuration precedence,
//! submission validation, schema v7 migration, legacy compatibility, and
//! controlled subprocess execution against assigned alias settings.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

use factory::config::ProjectConfig;
use factory::executor::{shell_quote, CommandExecutor, Executor};
use factory::git::Git;
use factory::lifecycle;
use factory::orchestrator::Orchestrator;
use factory::projects::Projects;
use factory::secrets::{CredentialStore, SecretError};
use factory::storage::{NewTask, Store, TaskRecord};
use factory::task::{Stage, TaskState};

static FACTORY_HOME: LazyLock<PathBuf> = LazyLock::new(|| {
    let dir = std::env::temp_dir().join(format!("factory-executors-{}", std::process::id()));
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
        let name = format!("exec-{}-{}", std::process::id(), id);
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

    fn command(script: &Path, args: &str) -> String {
        let base = format!("/bin/sh {}", shell_quote(&script.to_string_lossy()));
        if args.is_empty() {
            base
        } else {
            format!("{base} {args}")
        }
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

    async fn run_next(&self, store: &Store) -> TaskRecord {
        let claimed = store.claim_next_task().await.unwrap().unwrap();
        let executor: Arc<dyn Executor> = Arc::new(self.executor());
        let orchestrator = Orchestrator::new(store.clone(), Git::new(), executor);
        orchestrator.run_task(claimed.clone()).await.unwrap();
        store.get_task(&claimed.id).await.unwrap().unwrap()
    }

    async fn submit(&self, store: &Store, title: &str) -> TaskRecord {
        Projects::new(store)
            .submit(&self.project_id, title, &format!("# {title}\n"))
            .await
            .unwrap()
    }
}

fn project_config(
    default: Option<&str>,
    executor_tables: &str,
    validation_commands: &[&str],
) -> String {
    let default_line = default
        .map(|alias| format!("default_executor = {alias:?}\n"))
        .unwrap_or_default();
    let commands = validation_commands
        .iter()
        .map(|command| format!("{command:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"[project]
name = "{{NAME}}"
{default_line}
{executor_tables}

[validation]
commands = [{commands}]
timeout_seconds = 10

[permissions]
allow = ["file_write", "network", "subprocess"]
"#
    )
}

fn log_lines(path: &Path) -> Vec<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_string)
            .collect(),
        Err(_) => Vec::new(),
    }
}

#[tokio::test]
async fn persistent_repair_uses_selected_command_env_budget_and_resume() {
    let fx = Fixture::new();
    let a_log = fx.tmp.join("agent-a.log");
    let b_log = fx.tmp.join("agent-b.log");
    let a_log_shell = shell_quote(&a_log.to_string_lossy());
    let script_a_body = format!(
        r#"#!/bin/sh
LOG={a_log_shell}
printf 'ARGS=%s TAG=%s ATTEMPT=%s\n' "$*" "$EXEC_TAG" "$FACTORY_ATTEMPT" >> "$LOG"
cat >/dev/null
session_dir=""
resume_path=""
for arg in "$@"; do
  case "$arg" in
    --session-dir=*) session_dir="${{arg#--session-dir=}}" ;;
    --resume=*) resume_path="${{arg#--resume=}}" ;;
  esac
done
if [ -n "$session_dir" ]; then
  mkdir -p "$session_dir"
  printf 'conversation\n' > "$session_dir/conversation.txt"
fi
if [ -n "$resume_path" ]; then
  if [ ! -f "$resume_path" ]; then
    echo missing-session >&2
    exit 9
  fi
  printf 'good\n' > result.txt
else
  printf 'bad\n' > result.txt
fi
"#
    );
    let script_a = fx.script("agent-a.sh", &script_a_body);
    let b_log_shell = shell_quote(&b_log.to_string_lossy());
    let script_b = fx.script(
        "agent-b.sh",
        &format!(
            "#!/bin/sh\nprintf 'B %s\\n' \"$*\" >> {b_log_shell}\ncat >/dev/null\nprintf 'good\\n' > result.txt\n"
        ),
    );
    fx.write_project_config(&project_config(
        Some("alpha"),
        &format!(
            r#"[executors.alpha]
description = "Alpha executor"
command = {command_a:?}
timeout_seconds = 30
max_attempts = 2
env = {{ EXEC_TAG = "alpha-env" }}
[executors.alpha.session]
mode = "persistent"
start_args = '--session-dir="$FACTORY_SESSION_DIR"'
resume_args = '--resume="$FACTORY_SESSION_PATH"'

[executors.beta]
description = "Beta executor"
command = {command_b:?}
timeout_seconds = 30
max_attempts = 1
env = {{ EXEC_TAG = "beta-env" }}
"#,
            command_a = Fixture::command(&script_a, ""),
            command_b = Fixture::command(&script_b, ""),
        ),
        &["grep -qx good result.txt"],
    ));
    fx.write_machine_config("[executors.unused]\ncommand = \"/bin/true\"\n");

    let store = fx.init_store().await;
    let task = fx.submit(&store, "Repair").await;
    assert_eq!(task.executor_alias.as_deref(), Some("alpha"));

    let done = fx.run_next(&store).await;
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(done.executor_alias.as_deref(), Some("alpha"));
    assert_eq!(done.attempts_used, 2);
    assert_eq!(done.max_attempts, Some(2));
    assert_eq!(done.failure_stage, None);

    let a_lines = log_lines(&a_log);
    assert_eq!(a_lines.len(), 2, "{a_lines:?}");
    assert!(a_lines[0].contains("ARGS=--session-dir="), "{}", a_lines[0]);
    assert!(a_lines[0].contains("TAG=alpha-env"), "{}", a_lines[0]);
    assert!(a_lines[0].contains("ATTEMPT=1"), "{}", a_lines[0]);
    assert!(a_lines[1].contains("ARGS=--resume="), "{}", a_lines[1]);
    assert!(a_lines[1].contains("TAG=alpha-env"), "{}", a_lines[1]);
    assert!(a_lines[1].contains("ATTEMPT=2"), "{}", a_lines[1]);
    assert!(
        !b_log.exists() || log_lines(&b_log).is_empty(),
        "non-selected executor must never run"
    );

    let attempts = store.task_attempts(&task.id).await.unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].validation_verdict.as_deref(), Some("FAIL"));
    assert_eq!(attempts[1].validation_verdict.as_deref(), Some("PASS"));
    assert!(attempts[0].session_id.is_some());
    assert_eq!(attempts[0].session_id, attempts[1].session_id);

    let events = store.task_events(&task.id).await.unwrap();
    let selected = events
        .iter()
        .find(|event| event.kind == "executor_selected")
        .unwrap();
    assert!(selected
        .detail
        .as_deref()
        .unwrap_or("")
        .contains("alias=alpha"));
    assert!(events.iter().any(|event| event.kind == "session_backend"));
}

#[tokio::test]
async fn alias_timeout_limit_and_repair_budget_are_enforced() {
    let fx = Fixture::new();
    let slow_log = fx.tmp.join("slow.log");
    let slow_log_shell = shell_quote(&slow_log.to_string_lossy());
    let slow = fx.script(
        "slow.sh",
        &format!(
            "#!/bin/sh\nprintf 'slow %s\\n' \"$FACTORY_ATTEMPT\" >> {slow_log_shell}\ncat >/dev/null\nsleep 10\n"
        ),
    );
    fx.write_project_config(&project_config(
        Some("slow"),
        &format!(
            r#"[executors.slow]
command = {command:?}
timeout_seconds = 1
max_attempts = 5
env = {{ EXEC_TAG = "slow-env" }}
"#,
            command = Fixture::command(&slow, ""),
        ),
        &[],
    ));
    fx.write_machine_config("");
    let store = fx.init_store().await;
    let task = fx.submit(&store, "Timeout").await;
    assert_eq!(task.executor_alias.as_deref(), Some("slow"));
    let done = fx.run_next(&store).await;
    assert_eq!(done.outcome.as_deref(), Some("ERROR"));
    assert_eq!(done.failure_stage, Some(Stage::ExecutionTimeout));
    let detail = done.failure_detail.as_deref().unwrap_or("");
    assert!(detail.contains("exceeded 1s"), "{detail}");
    assert!(detail.contains("slow"), "{detail}");
    assert_eq!(log_lines(&slow_log).len(), 1);
    assert_eq!(done.attempts_used, 1);
}

#[tokio::test]
async fn unknown_aliases_are_rejected_without_queue_or_chain_changes() {
    let fx = Fixture::new();
    let script = fx.script("noop.sh", "#!/bin/sh\ncat >/dev/null\n");
    fx.write_project_config(&project_config(
        Some("alpha"),
        &format!(
            r#"[executors.alpha]
command = {command:?}
[executors.beta]
command = {command:?}
"#,
            command = Fixture::command(&script, ""),
        ),
        &[],
    ));
    fx.write_machine_config("");
    let store = fx.init_store().await;
    let projects = Projects::new(&store);

    let first = projects
        .submit_with_executor(&fx.project_id, "Explicit", "# Explicit\n", Some("beta"))
        .await
        .unwrap();
    assert_eq!(first.executor_alias.as_deref(), Some("beta"));
    let second = fx.submit(&store, "Default").await;
    assert_eq!(second.executor_alias.as_deref(), Some("alpha"));

    let before_tasks = store.list_tasks(Some(&fx.project_id)).await.unwrap();
    let before_events = store.task_events(&first.id).await.unwrap();
    let err = projects
        .submit_with_executor(&fx.project_id, "Bad", "# Bad\n", Some("missing"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("unknown executor alias 'missing'"), "{err}");
    assert_eq!(
        store.list_tasks(Some(&fx.project_id)).await.unwrap().len(),
        before_tasks.len()
    );
    assert_eq!(store.task_events(&first.id).await.unwrap().len(), before_events.len());

    let follow = projects
        .submit_follow_up_with_executor(
            &fx.project_id,
            "BadFollow",
            "# BadFollow\n",
            &second.id,
            None,
            Some("missing"),
        )
        .await
        .unwrap_err();
    assert!(follow.to_string().contains("missing"), "{follow}");
    assert_eq!(
        store.list_tasks(Some(&fx.project_id)).await.unwrap().len(),
        before_tasks.len()
    );
    let second_after = store.get_task(&second.id).await.unwrap().unwrap();
    assert!(second_after.follow_ups.is_empty());
    assert_eq!(second_after.state, TaskState::Queued);

    // Explicit selection works without any default, while default selection
    // errors without inserting a task.
    fx.write_project_config(&project_config(
        None,
        &format!(
            r#"[executors.alpha]
command = {command:?}
[executors.beta]
command = {command:?}
"#,
            command = Fixture::command(&script, ""),
        ),
        &[],
    ));
    let no_default = projects
        .submit(&fx.project_id, "NoDefault", "# NoDefault\n")
        .await
        .unwrap_err();
    assert!(no_default.to_string().contains("no executor selected"), "{no_default}");
    assert_eq!(
        store.list_tasks(Some(&fx.project_id)).await.unwrap().len(),
        before_tasks.len()
    );
    let explicit = projects
        .submit_with_executor(&fx.project_id, "ExplicitOnly", "# ExplicitOnly\n", Some("beta"))
        .await
        .unwrap();
    assert_eq!(explicit.executor_alias.as_deref(), Some("beta"));

    // Unknown project default rejects before insertion and never falls back
    // to the legacy or global aliases.
    fx.write_project_config(&project_config(
        Some("missing"),
        &format!(
            r#"[executor]
command = {command:?}
"#,
            command = Fixture::command(&script, ""),
        ),
        &[],
    ));
    let count_before = store.list_tasks(Some(&fx.project_id)).await.unwrap().len();
    let bad_default = projects
        .submit(&fx.project_id, "BadDefault", "# BadDefault\n")
        .await
        .unwrap_err();
    assert!(bad_default.to_string().contains("missing"), "{bad_default}");
    assert_eq!(
        store.list_tasks(Some(&fx.project_id)).await.unwrap().len(),
        count_before
    );
}

#[tokio::test]
async fn blocked_follow_up_persists_assigned_alias() {
    let fx = Fixture::new();
    let script = fx.script("noop.sh", "#!/bin/sh\ncat >/dev/null\n");
    fx.write_project_config(&project_config(
        Some("alpha"),
        &format!(
            r#"[executors.alpha]
command = {command:?}
[executors.beta]
command = {command:?}
"#,
            command = Fixture::command(&script, ""),
        ),
        &[],
    ));
    fx.write_machine_config("");
    let store = fx.init_store().await;
    let projects = Projects::new(&store);
    let a = fx.submit(&store, "Root").await;
    let b = projects
        .submit_follow_up(&fx.project_id, "Blocked", "# Blocked\n", &a.id, None)
        .await
        .unwrap();
    assert_eq!(b.state, TaskState::Blocked);
    assert_eq!(b.executor_alias.as_deref(), Some("alpha"));
    assert_eq!(b.depends_on.as_deref(), Some(a.id.as_str()));
    let c = projects
        .submit_follow_up_with_executor(
            &fx.project_id,
            "BlockedExplicit",
            "# BlockedExplicit\n",
            &a.id,
            Some("append"),
            Some("beta"),
        )
        .await
        .unwrap();
    assert_eq!(c.state, TaskState::Blocked);
    assert_eq!(c.executor_alias.as_deref(), Some("beta"));
    assert_eq!(c.depends_on.as_deref(), Some(b.id.as_str()));
}

#[tokio::test]
async fn corrective_task_persists_current_default_alias() {
    let fx = Fixture::new();
    let broken = fx.script("broken.sh", "#!/bin/sh\ncat >/dev/null\nexit 7\n");
    fx.write_project_config(&project_config(
        Some("alpha"),
        &format!(
            r#"[executors.alpha]
command = {command:?}
timeout_seconds = 30
max_attempts = 1
"#,
            command = Fixture::command(&broken, ""),
        ),
        &[],
    ));
    fx.write_machine_config("");
    let store = fx.init_store().await;
    let failed_task = fx.submit(&store, "Failing").await;
    assert_eq!(failed_task.executor_alias.as_deref(), Some("alpha"));
    let done = fx.run_next(&store).await;
    assert_eq!(done.id, failed_task.id);
    assert_eq!(done.outcome.as_deref(), Some("ERROR"));
    let fix = lifecycle::insert_fix(&store, &failed_task.id, "Fix", "# Fix\n")
        .await
        .unwrap();
    assert_eq!(fix.executor_alias.as_deref(), Some("alpha"));
    assert_eq!(fix.state, TaskState::Queued);
    assert_eq!(fix.depends_on, None);
    assert_eq!(fix.follow_ups, vec![failed_task.id.clone()]);
    let failed_after = store.get_task(&failed_task.id).await.unwrap().unwrap();
    assert_eq!(failed_after.depends_on.as_deref(), Some(fix.id.as_str()));
    assert!(failed_after.follow_ups.is_empty());
}

#[tokio::test]
async fn alias_retained_across_default_changes_restart_and_retry_settings_change() {
    let fx = Fixture::new();
    let a_log = fx.tmp.join("a.log");
    let a2_log = fx.tmp.join("a2.log");
    let b_log = fx.tmp.join("b.log");
    let log_script = |name: &str, marker: &str, log: &Path, fail: bool| {
        let body = format!(
            "#!/bin/sh\nprintf '{marker} attempt=%s tag=%s\\n' \"$FACTORY_ATTEMPT\" \"$EXEC_TAG\" >> {}\ncat >/dev/null\nprintf 'ok\\n' > changed.txt\n{}",
            shell_quote(&log.to_string_lossy()),
            if fail { "exit 7" } else { "exit 0" }
        );
        fx.script(name, &body)
    };
    let script_a = log_script("a.sh", "A", &a_log, false);
    let script_a2 = log_script("a2-fail.sh", "A2", &a2_log, true);
    let script_b = log_script("b.sh", "B", &b_log, false);

    let config = |default: &str, alpha_command: &str, alpha_tag: &str| {
        project_config(
            Some(default),
            &format!(
                r#"[executors.alpha]
command = {alpha:?}
timeout_seconds = 30
max_attempts = 3
env = {{ EXEC_TAG = {alpha_tag:?} }}
[executors.beta]
command = {beta:?}
timeout_seconds = 30
max_attempts = 1
env = {{ EXEC_TAG = "beta-env" }}
"#,
                alpha = alpha_command,
                beta = Fixture::command(&script_b, ""),
            ),
            &[],
        )
    };

    fx.write_project_config(&config("alpha", &Fixture::command(&script_a, ""), "alpha-env"));
    fx.write_machine_config("");
    let store = fx.init_store().await;
    let task = fx.submit(&store, "Default change").await;
    assert_eq!(task.executor_alias.as_deref(), Some("alpha"));

    // Change the project default and restart with a fresh store handle: the
    // task retains its assigned alias and command.
    fx.write_project_config(&config("beta", &Fixture::command(&script_a, ""), "alpha-env"));
    drop(store);
    let restarted = Store::open(&fx.db)
        .await
        .unwrap()
        .with_machine_config_path(&fx.machine)
        .with_credentials(Arc::new(NoCreds));
    let done = fx.run_next(&restarted).await;
    assert_eq!(done.id, task.id);
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(done.executor_alias.as_deref(), Some("alpha"));
    let a_lines = log_lines(&a_log);
    assert_eq!(a_lines.len(), 1);
    assert!(a_lines[0].starts_with("A "), "{}", a_lines[0]);
    assert!(a_lines[0].contains("tag=alpha-env"), "{}", a_lines[0]);
    assert!(log_lines(&b_log).is_empty());

    // Fail a task on one version of alias alpha, change the alias settings,
    // retry, and confirm the same alias now runs the new settings with a
    // fresh attempt/session budget.
    fx.write_project_config(&config(
        "beta",
        &Fixture::command(&script_a2, ""),
        "alpha-v1",
    ));
    let failing = Projects::new(&restarted)
        .submit_with_executor(
            &fx.project_id,
            "Retry settings",
            "# Retry settings\n",
            Some("alpha"),
        )
        .await
        .unwrap();
    assert_eq!(failing.executor_alias.as_deref(), Some("alpha"));
    let failed = fx.run_next(&restarted).await;
    assert_eq!(failed.id, failing.id);
    assert_eq!(failed.outcome.as_deref(), Some("ERROR"));
    assert_eq!(failed.attempts_used, 1);
    let a2_lines = log_lines(&a2_log);
    assert_eq!(a2_lines.len(), 1);

    fx.write_project_config(&config("beta", &Fixture::command(&script_b, ""), "alpha-v2"));
    let retried = lifecycle::retry(&restarted, &failing.id).await.unwrap();
    assert_eq!(retried.executor_alias.as_deref(), Some("alpha"));
    assert_eq!(retried.attempts_used, 0);
    assert_eq!(retried.session_id, None);
    assert_eq!(retried.max_attempts, None);
    let done_retry = fx.run_next(&restarted).await;
    assert_eq!(done_retry.id, failing.id);
    assert_eq!(done_retry.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(done_retry.executor_alias.as_deref(), Some("alpha"));
    assert_eq!(done_retry.attempts_used, 1);
    let b_lines = log_lines(&b_log);
    assert_eq!(b_lines.len(), 1, "{b_lines:?}");
    assert!(b_lines[0].starts_with("B "), "{}", b_lines[0]);
    assert!(b_lines[0].contains("tag=alpha-v2"), "{}", b_lines[0]);
    assert_eq!(log_lines(&a2_log).len(), 1);

    // Pause and resume retain the assigned alias even though the project
    // default points at beta.
    let paused = Projects::new(&restarted)
        .submit_with_executor(
            &fx.project_id,
            "Paused",
            "# Paused\n",
            Some("alpha"),
        )
        .await
        .unwrap();
    assert_eq!(paused.executor_alias.as_deref(), Some("alpha"));
    lifecycle::pause(&restarted, &paused.id).await.unwrap();
    fx.write_project_config(&config("beta", &Fixture::command(&script_b, ""), "alpha-v3"));
    let resumed = lifecycle::resume(&restarted, &paused.id).await.unwrap();
    assert_eq!(resumed.executor_alias.as_deref(), Some("alpha"));
    assert_eq!(resumed.state, TaskState::Queued);
    let done_paused = fx.run_next(&restarted).await;
    assert_eq!(done_paused.id, paused.id);
    assert_eq!(done_paused.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(done_paused.executor_alias.as_deref(), Some("alpha"));
    let b_lines = log_lines(&b_log);
    assert_eq!(b_lines.len(), 2, "{b_lines:?}");
    assert!(b_lines[1].contains("tag=alpha-v3"), "{}", b_lines[1]);
}

#[tokio::test]
async fn incompatible_session_is_not_forwarded_and_alias_removal_never_falls_back() {
    let fx = Fixture::new();
    let a_log = fx.tmp.join("a.log");
    let b_log = fx.tmp.join("b.log");
    let a_log_shell = shell_quote(&a_log.to_string_lossy());
    let script_a_body = format!(
        r#"#!/bin/sh
LOG={a_log_shell}
printf 'A ARGS=%s\n' "$*" >> "$LOG"
cat >/dev/null
session_dir=""
for arg in "$@"; do
  case "$arg" in
    --session-dir=*) session_dir="${{arg#--session-dir=}}" ;;
  esac
done
if [ -n "$session_dir" ]; then
  mkdir -p "$session_dir"
  printf 'session\n' > "$session_dir/session.txt"
fi
printf 'bad\n' > result.txt
"#
    );
    let script_a = fx.script("a.sh", &script_a_body);
    let b_log_shell = shell_quote(&b_log.to_string_lossy());
    let script_b = fx.script(
        "b.sh",
        &format!(
            r#"#!/bin/sh
printf 'B ARGS=%s\n' "$*" >> {b_log_shell}
cat >/dev/null
session_dir=""
for arg in "$@"; do
  case "$arg" in
    --session-dir=*) session_dir="${{arg#--session-dir=}}" ;;
  esac
done
if [ -n "$session_dir" ]; then
  mkdir -p "$session_dir"
  printf 'session\n' > "$session_dir/session.txt"
fi
printf 'good\n' > result.txt
"#
        ),
    );
    let config = |alpha_command: Option<String>| {
        let alpha_block = alpha_command
            .map(|command| {
                format!(
                    r#"[executors.alpha]
command = {command:?}
timeout_seconds = 30
max_attempts = 1
[executors.alpha.session]
mode = "persistent"
start_args = '--session-dir="$FACTORY_SESSION_DIR"'
resume_args = '--resume="$FACTORY_SESSION_PATH"'
"#
                )
            })
            .unwrap_or_default();
        project_config(
            Some("alpha"),
            &format!(
                r#"{alpha_block}
[executors.beta]
command = {command:?}
timeout_seconds = 30
max_attempts = 1
[executors.beta.session]
mode = "persistent"
start_args = '--session-dir="$FACTORY_SESSION_DIR"'
resume_args = '--resume="$FACTORY_SESSION_PATH"'
"#,
                command = Fixture::command(&script_b, ""),
            ),
            &["grep -qx good result.txt"],
        )
    };

    fx.write_project_config(&config(Some(Fixture::command(&script_a, ""))));
    fx.write_machine_config("");
    let store = fx.init_store().await;
    let task = fx.submit(&store, "Session").await;
    assert_eq!(task.executor_alias.as_deref(), Some("alpha"));
    let failed = fx.run_next(&store).await;
    assert_eq!(failed.outcome.as_deref(), Some("EXHAUSTED"));
    assert!(failed.session_id.is_some());
    assert_eq!(log_lines(&a_log).len(), 1);
    assert!(log_lines(&b_log).is_empty());

    // Simulate resuming the parked execution after changing alias alpha's
    // backend. The recorded session must not be forwarded to script B.
    sqlx::query(
        "UPDATE tasks SET state = 'queued', outcome = NULL, failure_stage = NULL,
                failure_detail = NULL, started_at = NULL, finished_at = NULL,
                attempts_used = 0, max_attempts = NULL, validation_json = NULL,
                executor_output_tail = NULL
         WHERE id = ?",
    )
    .bind(&task.id)
    .execute(store.pool())
    .await
    .unwrap();
    fx.write_project_config(&config(Some(Fixture::command(&script_b, ""))));
    let incompatible = fx.run_next(&store).await;
    assert_eq!(incompatible.id, task.id);
    assert_eq!(incompatible.outcome.as_deref(), Some("ERROR"));
    assert_eq!(incompatible.failure_stage, Some(Stage::Session));
    let detail = incompatible.failure_detail.as_deref().unwrap_or("");
    assert!(detail.contains("incompatible executor settings"), "{detail}");
    assert!(
        log_lines(&b_log).is_empty(),
        "incompatible session must not invoke the new backend"
    );

    // Retry resets attempt and session data, so the new backend can run
    // fresh under the retained alias.
    let retried = lifecycle::retry(&store, &task.id).await.unwrap();
    assert_eq!(retried.executor_alias.as_deref(), Some("alpha"));
    assert_eq!(retried.session_id, None);
    assert_eq!(retried.attempts_used, 0);
    let recovered = fx.run_next(&store).await;
    assert_eq!(recovered.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(recovered.executor_alias.as_deref(), Some("alpha"));
    let b_lines = log_lines(&b_log);
    assert_eq!(b_lines.len(), 1, "{b_lines:?}");
    assert!(b_lines[0].starts_with("B ARGS="), "{}", b_lines[0]);
    assert!(!b_lines[0].contains("--resume="), "{}", b_lines[0]);

    // Removing a project-defined alias makes an already assigned task fail
    // explicitly without running the configured default alias.
    let c_log = fx.tmp.join("c.log");
    let c_log_shell = shell_quote(&c_log.to_string_lossy());
    let script_c = fx.script(
        "c.sh",
        &format!("#!/bin/sh\nprintf 'C\\n' >> {c_log_shell}\ncat >/dev/null\nprintf 'good\\n' > result.txt\n"),
    );
    let b2_log = fx.tmp.join("b2.log");
    let b2_log_shell = shell_quote(&b2_log.to_string_lossy());
    let script_b2 = fx.script(
        "b2.sh",
        &format!("#!/bin/sh\nprintf 'B2\\n' >> {b2_log_shell}\ncat >/dev/null\nprintf 'good\\n' > result.txt\n"),
    );
    fx.write_project_config(&project_config(
        Some("ghost"),
        &format!(
            r#"[executors.ghost]
command = {ghost:?}
timeout_seconds = 30
max_attempts = 1
[executors.beta]
command = {beta:?}
timeout_seconds = 30
max_attempts = 1
"#,
            ghost = Fixture::command(&script_c, ""),
            beta = Fixture::command(&script_b2, ""),
        ),
        &[],
    ));
    let ghost_task = fx.submit(&store, "Ghost").await;
    assert_eq!(ghost_task.executor_alias.as_deref(), Some("ghost"));
    fx.write_project_config(&project_config(
        Some("beta"),
        &format!(
            r#"[executors.beta]
command = {beta:?}
timeout_seconds = 30
max_attempts = 1
"#,
            beta = Fixture::command(&script_b2, ""),
        ),
        &[],
    ));
    let removed = fx.run_next(&store).await;
    assert_eq!(removed.id, ghost_task.id);
    assert_eq!(removed.outcome.as_deref(), Some("ERROR"));
    assert_eq!(removed.failure_stage, Some(Stage::ExecutorStartup));
    let detail = removed.failure_detail.as_deref().unwrap_or("");
    assert!(detail.contains("assigned executor 'ghost' is unavailable"), "{detail}");
    assert!(log_lines(&c_log).is_empty());
    assert!(log_lines(&b2_log).is_empty());
    assert_eq!(removed.executor_alias.as_deref(), Some("ghost"));
}

#[tokio::test]
async fn missing_legacy_for_unassigned_task_fails_without_default_and_recovers() {
    let fx = Fixture::new();
    let new_log = fx.tmp.join("new.log");
    let new_script = fx.script(
        "new.sh",
        &format!(
            "#!/bin/sh\nprintf 'NEW\\n' >> {}\ncat >/dev/null\nprintf 'default\\n' > default.txt\n",
            shell_quote(&new_log.to_string_lossy())
        ),
    );
    let legacy_log = fx.tmp.join("legacy.log");
    let legacy_script = fx.script(
        "legacy.sh",
        &format!(
            "#!/bin/sh\nprintf 'LEGACY %s\\n' \"$*\" >> {}\ncat >/dev/null\nprintf 'legacy\\n' > legacy.txt\n",
            shell_quote(&legacy_log.to_string_lossy())
        ),
    );
    fx.write_project_config(&project_config(None, "", &[]));
    fx.write_machine_config(&format!(
        r#"[execution]
default_executor = "new"
[executors.new]
command = {command:?}
timeout_seconds = 30
max_attempts = 1
"#,
        command = Fixture::command(&new_script, ""),
    ));
    let store = fx.init_store().await;
    let old = store
        .insert_task(&NewTask {
            id: "TASK-OLD".to_string(),
            project_id: fx.project_id.clone(),
            title: "Old unassigned".to_string(),
            specification: "# Old\n".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(old.executor_alias, None);
    let failed = fx.run_next(&store).await;
    assert_eq!(failed.id, "TASK-OLD");
    assert_eq!(failed.outcome.as_deref(), Some("ERROR"));
    assert_eq!(failed.failure_stage, Some(Stage::ExecutorStartup));
    assert_eq!(failed.executor_alias, None);
    let detail = failed.failure_detail.as_deref().unwrap_or("");
    assert!(detail.contains("no recorded executor alias"), "{detail}");
    assert!(detail.contains("refusing to substitute"), "{detail}");
    assert!(log_lines(&new_log).is_empty());

    // Adding the identifiable converted legacy executor and retrying recovers
    // without ever substituting the configured global default.
    fx.write_project_config(&project_config(
        None,
        &format!(
            r#"[executors.legacy]
description = "Converted legacy"
command = {command:?}
timeout_seconds = 30
max_attempts = 1
"#,
            command = Fixture::command(&legacy_script, ""),
        ),
        &[],
    ));
    let retried = lifecycle::retry(&store, "TASK-OLD").await.unwrap();
    assert_eq!(retried.executor_alias, None);
    let recovered = fx.run_next(&store).await;
    assert_eq!(recovered.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(recovered.executor_alias.as_deref(), Some("legacy"));
    assert_eq!(log_lines(&legacy_log).len(), 1);
    assert!(log_lines(&new_log).is_empty());
}

async fn create_v6_database(path: &Path, project_id: &str, repo_path: &str, name: &str, session_path: &str) {
    let opts = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .unwrap();
    for statement in [
        "CREATE TABLE schema_version (version INTEGER NOT NULL)",
        "INSERT INTO schema_version (version) VALUES (6)",
        "CREATE TABLE projects (id TEXT PRIMARY KEY, repo_path TEXT NOT NULL UNIQUE, name TEXT NOT NULL, base_branch TEXT NOT NULL DEFAULT 'main', registered_at TEXT NOT NULL)",
        "CREATE TABLE tasks (id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id), title TEXT NOT NULL, specification TEXT NOT NULL, state TEXT NOT NULL, submitted_at TEXT NOT NULL, started_at TEXT, finished_at TEXT, outcome TEXT, failure_stage TEXT, failure_detail TEXT, branch TEXT, commit_ref TEXT, workspace_path TEXT, validation_json TEXT, executor_output_tail TEXT, attempts_used INTEGER NOT NULL DEFAULT 0, max_attempts INTEGER, session_id TEXT, claim_generation INTEGER NOT NULL DEFAULT 0, depends_on TEXT, branch_inherited INTEGER NOT NULL DEFAULT 0)",
        "CREATE UNIQUE INDEX idx_tasks_depends_on ON tasks(depends_on) WHERE depends_on IS NOT NULL",
        "CREATE INDEX idx_tasks_branch ON tasks(project_id, branch)",
        "CREATE TABLE task_events (id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL REFERENCES tasks(id), at TEXT NOT NULL, kind TEXT NOT NULL, detail TEXT)",
        "CREATE TABLE notifications (id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL REFERENCES tasks(id), project_id TEXT, event TEXT NOT NULL, message TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'pending', attempts INTEGER NOT NULL DEFAULT 0, next_attempt_at TEXT, last_attempt_at TEXT, last_error TEXT, created_at TEXT NOT NULL, delivered_at TEXT)",
        "CREATE TABLE task_attempts (id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL REFERENCES tasks(id), attempt_number INTEGER NOT NULL, started_at TEXT NOT NULL, finished_at TEXT NOT NULL, executor_success INTEGER, exit_code INTEGER, timed_out INTEGER NOT NULL DEFAULT 0, permission_denied INTEGER NOT NULL DEFAULT 0, output_tail TEXT, validation_verdict TEXT, validation_json TEXT, session_id TEXT, outcome TEXT NOT NULL, error_detail TEXT)",
        "CREATE TABLE task_log_events (task_id TEXT NOT NULL REFERENCES tasks(id), seq INTEGER NOT NULL, attempt INTEGER, timestamp TEXT, kind TEXT NOT NULL, stream TEXT, payload TEXT NOT NULL, PRIMARY KEY (task_id, seq))",
        "CREATE TABLE legacy_log_migrations (task_id TEXT PRIMARY KEY, migrated_at TEXT NOT NULL, bytes INTEGER NOT NULL, event_seq INTEGER NOT NULL)",
    ] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    sqlx::query(
        "INSERT INTO projects (id, repo_path, name, base_branch, registered_at) VALUES (?, ?, ?, 'main', '2025-01-01T00:00:00Z')",
    )
    .bind(project_id)
    .bind(repo_path)
    .bind(name)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO tasks (id, project_id, title, specification, state, submitted_at, started_at, finished_at, outcome, branch, commit_ref, workspace_path, validation_json, executor_output_tail, attempts_used, max_attempts, session_id, claim_generation, depends_on, branch_inherited) VALUES ('TASK-001', ?, 'Historical', '# Historical', 'terminal', '2025-01-01T00:00:01Z', '2025-01-01T00:00:02Z', '2025-01-01T00:00:03Z', 'SUCCEEDED', 'factory/TASK-001-historical', 'abc123', '/tmp/historical-ws', '{\"skipped\":true}', 'old tail', 1, 2, 'old-session', 1, NULL, 0)",
    )
    .bind(project_id)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO tasks (id, project_id, title, specification, state, submitted_at, attempts_used, max_attempts, session_id, claim_generation, depends_on, branch_inherited) VALUES ('TASK-002', ?, 'Migrated', '# Migrated', 'queued', '2025-01-02T00:00:00Z', 0, NULL, ?, 0, NULL, 0)",
    )
    .bind(project_id)
    .bind(session_path)
    .execute(&pool)
    .await
    .unwrap();

    let branch = factory::task::task_branch_name("TASK-002", "Migrated");
    sqlx::query(
        "INSERT INTO tasks (id, project_id, title, specification, state, submitted_at, branch, depends_on, branch_inherited) VALUES ('TASK-003', ?, 'Blocked', '# Blocked', 'blocked', '2025-01-02T00:00:01Z', ?, 'TASK-002', 1)",
    )
    .bind(project_id)
    .bind(branch)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO tasks (id, project_id, title, specification, state, submitted_at, started_at, branch, workspace_path, attempts_used, max_attempts, session_id, claim_generation, branch_inherited) VALUES ('TASK-004', ?, 'Running', '# Running', 'running', '2025-01-03T00:00:00Z', '2025-01-03T00:00:01Z', 'factory/TASK-004-active', '/tmp/active-ws', 1, 3, 'active-session', 2, 0)",
    )
    .bind(project_id)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO task_events (task_id, at, kind, detail) VALUES ('TASK-001', '2025-01-01T00:00:01Z', 'submitted', NULL), ('TASK-001', '2025-01-01T00:00:03Z', 'result_completed', NULL), ('TASK-001', '2025-01-01T00:00:03Z', 'state_terminal', NULL)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO task_attempts (task_id, attempt_number, started_at, finished_at, executor_success, exit_code, timed_out, permission_denied, output_tail, validation_verdict, validation_json, session_id, outcome, error_detail) VALUES ('TASK-001', 1, '2025-01-01T00:00:02Z', '2025-01-01T00:00:03Z', 1, 0, 0, 0, 'old tail', 'SKIPPED', '{\"skipped\":true}', 'old-session', 'SUCCEEDED', NULL)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO task_log_events (task_id, seq, attempt, timestamp, kind, stream, payload) VALUES ('TASK-001', 1, 1, '2025-01-01T00:00:02Z', 'generic_output', 'stdout', '{\"text\":\"historical log\"}')",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
}

#[tokio::test]
async fn fresh_database_v7_reopens_and_preserves_alias_and_chain() {
    let fx = Fixture::new();
    let script = fx.script("noop.sh", "#!/bin/sh\ncat >/dev/null\n");
    fx.write_project_config(&project_config(
        Some("alpha"),
        &format!(
            r#"[executors.alpha]
command = {command:?}
[executors.beta]
command = {command:?}
"#,
            command = Fixture::command(&script, ""),
        ),
        &[],
    ));
    fx.write_machine_config("");
    let store = fx.init_store().await;
    let projects = Projects::new(&store);
    let a = projects
        .submit(&fx.project_id, "A", "# A\n")
        .await
        .unwrap();
    let b = projects
        .submit_follow_up(&fx.project_id, "B", "# B\n", &a.id, None)
        .await
        .unwrap();
    let c = projects
        .submit_follow_up_with_executor(
            &fx.project_id,
            "C",
            "# C\n",
            &b.id,
            Some("append"),
            Some("beta"),
        )
        .await
        .unwrap();
    assert_eq!(a.executor_alias.as_deref(), Some("alpha"));
    assert_eq!(b.state, TaskState::Blocked);
    assert_eq!(b.executor_alias.as_deref(), Some("alpha"));
    assert_eq!(c.state, TaskState::Blocked);
    assert_eq!(c.executor_alias.as_deref(), Some("beta"));
    assert_eq!(c.depends_on.as_deref(), Some(b.id.as_str()));
    drop(store);

    for _ in 0..2 {
        let reopened = Store::open(&fx.db)
            .await
            .unwrap()
            .with_machine_config_path(&fx.machine)
            .with_credentials(Arc::new(NoCreds));
        let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM schema_version")
            .fetch_one(reopened.pool())
            .await
            .unwrap();
        assert_eq!(version, 10);
        let v10: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM schema_version WHERE version = 10")
                .fetch_one(reopened.pool())
                .await
                .unwrap();
        assert_eq!(v10, 1);
        let a2 = reopened.get_task(&a.id).await.unwrap().unwrap();
        assert_eq!(a2.executor_alias.as_deref(), Some("alpha"));
        let b2 = reopened.get_task(&b.id).await.unwrap().unwrap();
        assert_eq!(b2.executor_alias.as_deref(), Some("alpha"));
        assert_eq!(b2.follow_ups, vec![c.id.clone()]);
        let c2 = reopened.get_task(&c.id).await.unwrap().unwrap();
        assert_eq!(c2.executor_alias.as_deref(), Some("beta"));
        assert_eq!(c2.depends_on.as_deref(), Some(b.id.as_str()));
        assert_eq!(reopened.list_tasks(Some(&fx.project_id)).await.unwrap().len(), 3);
    }
}

#[tokio::test]
async fn populated_v6_upgrade_twice_preserves_history_and_runs_identifiable_legacy_session() {
    let fx = Fixture::new();
    let session_path = fx.tmp.join("restored-session.txt");
    std::fs::write(&session_path, "saved conversation\n").unwrap();
    let session_string = session_path.to_string_lossy().to_string();
    let legacy_log = fx.tmp.join("legacy.log");
    let legacy_script = fx.script(
        "legacy.sh",
        &format!(
            r#"#!/bin/sh
printf 'LEGACY ARGS=%s TAG=%s\n' "$*" "$LEGACY_TAG" >> {log}
cat >/dev/null
resume=""
for arg in "$@"; do
  case "$arg" in
    --resume=*) resume="${{arg#--resume=}}" ;;
  esac
done
if [ -z "$resume" ] || [ ! -f "$resume" ]; then
  echo missing-restored-session >&2
  exit 9
fi
printf 'migrated\n' > migrated.txt
"#,
            log = shell_quote(&legacy_log.to_string_lossy())
        ),
    );
    let new_log = fx.tmp.join("new.log");
    let new_script = fx.script(
        "new.sh",
        &format!(
            "#!/bin/sh\nprintf 'NEW\\n' >> {}\ncat >/dev/null\nprintf 'new\\n' > new.txt\n",
            shell_quote(&new_log.to_string_lossy())
        ),
    );
    fx.write_project_config(&project_config(
        None,
        &format!(
            r#"[executor]
command = {command:?}
timeout_seconds = 30
max_attempts = 5
env = {{ LEGACY_TAG = "legacy-env" }}
[executor.session]
mode = "persistent"
resume_args = '--resume="$FACTORY_SESSION_PATH"'
"#,
            command = Fixture::command(&legacy_script, ""),
        ),
        &[],
    ));
    fx.write_machine_config(&format!(
        r#"[execution]
default_executor = "new"
[executors.new]
command = {command:?}
timeout_seconds = 30
max_attempts = 1
"#,
        command = Fixture::command(&new_script, ""),
    ));
    create_v6_database(
        &fx.db,
        &fx.project_id,
        &fx.repo.to_string_lossy(),
        &fx.name,
        &session_string,
    )
    .await;

    let mut store = Store::open(&fx.db)
        .await
        .unwrap()
        .with_machine_config_path(&fx.machine)
        .with_credentials(Arc::new(NoCreds));
    for pass in 0..2 {
        let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM schema_version")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(version, 10, "pass {pass}");
        let v10: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM schema_version WHERE version = 10")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(v10, 1, "pass {pass}");

        let historical = store.get_task("TASK-001").await.unwrap().unwrap();
        assert_eq!(historical.executor_alias, None);
        assert_eq!(historical.outcome.as_deref(), Some("SUCCEEDED"));
        assert_eq!(historical.branch.as_deref(), Some("factory/TASK-001-historical"));
        assert_eq!(historical.commit.as_deref(), Some("abc123"));
        assert_eq!(historical.workspace_path.as_deref(), Some("/tmp/historical-ws"));
        assert_eq!(historical.validation_json.as_deref(), Some("{\"skipped\":true}"));
        assert_eq!(historical.executor_output_tail.as_deref(), Some("old tail"));
        assert_eq!(historical.session_id.as_deref(), Some("old-session"));
        assert_eq!(historical.claim_generation, 1);
        let attempts = store.task_attempts("TASK-001").await.unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].outcome, "SUCCEEDED");
        assert_eq!(attempts[0].session_id.as_deref(), Some("old-session"));
        assert_eq!(attempts[0].output_tail.as_deref(), Some("old tail"));
        let logs = store
            .query_task_logs("TASK-001", &factory::log_event::LogQuery::default())
            .await
            .unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].role, None);
        assert_eq!(logs[0].run, None);
        assert_eq!(logs[0].round, None);
        assert_eq!(
            logs[0].payload.get("text").and_then(|v| v.as_str()),
            Some("historical log")
        );
        let events = store.task_events("TASK-001").await.unwrap();
        assert!(events.iter().any(|event| event.kind == "result_completed"));

        let migrated = store.get_task("TASK-002").await.unwrap().unwrap();
        assert_eq!(migrated.executor_alias, None);
        assert_eq!(migrated.state, TaskState::Queued);
        assert_eq!(migrated.session_id.as_deref(), Some(session_string.as_str()));

        let blocked = store.get_task("TASK-003").await.unwrap().unwrap();
        assert_eq!(blocked.executor_alias, None);
        assert_eq!(blocked.state, TaskState::Blocked);
        assert_eq!(blocked.depends_on.as_deref(), Some("TASK-002"));
        assert!(blocked.branch_inherited);
        assert_eq!(
            blocked.branch.as_deref(),
            Some(factory::task::task_branch_name("TASK-002", "Migrated").as_str())
        );

        let running = store.get_task("TASK-004").await.unwrap().unwrap();
        assert_eq!(running.executor_alias, None);
        assert_eq!(running.state, TaskState::Running);
        assert_eq!(running.claim_generation, 2);
        assert_eq!(running.session_id.as_deref(), Some("active-session"));
        assert_eq!(running.workspace_path.as_deref(), Some("/tmp/active-ws"));

        if pass == 0 {
            drop(store);
            store = Store::open(&fx.db)
                .await
                .unwrap()
                .with_machine_config_path(&fx.machine)
                .with_credentials(Arc::new(NoCreds));
        }
    }

    // The migrated queued task resolves and persists only its identifiable
    // legacy executor, forwards the restored session, and ignores the global
    // default.
    let done = fx.run_next(&store).await;
    assert_eq!(done.id, "TASK-002");
    assert_eq!(done.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(done.executor_alias.as_deref(), Some("legacy"));
    let legacy_lines = log_lines(&legacy_log);
    assert_eq!(legacy_lines.len(), 1, "{legacy_lines:?}");
    assert!(legacy_lines[0].contains("--resume="), "{}", legacy_lines[0]);
    assert!(legacy_lines[0].contains("TAG=legacy-env"), "{}", legacy_lines[0]);
    assert!(log_lines(&new_log).is_empty());

    let released = store.get_task("TASK-003").await.unwrap().unwrap();
    assert_eq!(released.state, TaskState::Queued);
    assert_eq!(released.depends_on.as_deref(), Some("TASK-002"));
    assert_eq!(released.executor_alias, None);
    let historical_after = store.get_task("TASK-001").await.unwrap().unwrap();
    assert_eq!(historical_after.commit.as_deref(), Some("abc123"));
    assert_eq!(store.task_attempts("TASK-001").await.unwrap().len(), 1);
    let running_after = store.get_task("TASK-004").await.unwrap().unwrap();
    assert_eq!(running_after.state, TaskState::Running);
    assert_eq!(running_after.claim_generation, 2);
}

#[tokio::test]
async fn home_override_global_executor_default_is_authoritative() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let home_root = home.join(".factory");
    std::fs::create_dir_all(&home_root).unwrap();
    let home_script = tmp.path().join("home-agent.sh");
    std::fs::write(&home_script, "#!/bin/sh\ncat >/dev/null\n").unwrap();
    let home_config = format!(
        "[execution]\ndefault_executor = \"home-default\"\n[executors.home-default]\ncommand = {command:?}\n",
        command = Fixture::command(&home_script, "")
    );
    std::fs::write(home_root.join("config.toml"), &home_config).unwrap();

    let custom = tmp.path().join("custom-factory");
    std::fs::create_dir_all(&custom).unwrap();
    let custom_script = tmp.path().join("custom-agent.sh");
    std::fs::write(&custom_script, "#!/bin/sh\ncat >/dev/null\n").unwrap();
    let custom_config = format!(
        "[execution]\ndefault_executor = \"custom-default\"\n[executors.custom-default]\ncommand = {command:?}\n",
        command = Fixture::command(&custom_script, "")
    );
    std::fs::write(custom.join("config.toml"), &custom_config).unwrap();

    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    std::fs::write(repo.join("README.md"), "base\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base"]);
    std::fs::create_dir_all(repo.join(".factory")).unwrap();
    std::fs::write(
        repo.join(".factory/config.toml"),
        project_config(None, "", &[]).replace("{NAME}", "home-override"),
    )
    .unwrap();

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_factory"))
            .args(args)
            .current_dir(&repo)
            .env("HOME", &home)
            .env("FACTORY_HOME", &custom)
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("FACTORY_SANDBOX")
            .output()
            .unwrap()
    };
    let init = run(&["init"]);
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let spec = tmp.path().join("spec.md");
    std::fs::write(&spec, "# Override\n").unwrap();
    let submit = run(&["submit", spec.to_str().unwrap(), "--title", "Override"]);
    assert!(
        submit.status.success(),
        "submit failed: {}",
        String::from_utf8_lossy(&submit.stderr)
    );
    let stdout = String::from_utf8_lossy(&submit.stdout);
    let receipt: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    let task_id = receipt["task_id"].as_str().unwrap().to_string();

    let project_config = ProjectConfig::load(&repo).unwrap();
    assert!(project_config.executor.is_none());
    let store = Store::open(&custom.join("factory.db"))
        .await
        .unwrap()
        .with_machine_config_path(custom.join("config.toml"));
    let task = store.get_task(&task_id).await.unwrap().unwrap();
    assert_eq!(task.executor_alias.as_deref(), Some("custom-default"));
    assert!(!home_root.join("factory.db").exists());
    assert_eq!(
        std::fs::read_to_string(home_root.join("config.toml")).unwrap(),
        home_config
    );
    assert_eq!(
        std::fs::read_to_string(custom.join("config.toml")).unwrap(),
        custom_config
    );
}
