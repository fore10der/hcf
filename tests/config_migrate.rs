#![cfg(any(target_os = "macos", target_os = "linux"))]

//! CLI/config integration coverage for the optional legacy `[executor]` ->
//! `[executors.legacy]` migration: dry-run immutability, byte-identical
//! backups, equivalent resolution and persistent sessions, defaults,
//! unrelated settings, invalid/conflicting input diagnostics, no-ops,
//! competing edits, file protections and continuation of pre-conversion
//! legacy tasks.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, LazyLock};

use factory::config::{ExecutorCatalog, ExecutorSection, ProjectConfig, SessionMode};
use factory::config_migrate::ConfigMigrationPlan;
use factory::executor::{shell_quote, CommandExecutor, Executor};
use factory::git::Git;
use factory::lifecycle;
use factory::orchestrator::Orchestrator;
use factory::projects::Projects;
use factory::secrets::{CredentialStore, MachineConfig, SecretError};
use factory::storage::{NewTask, Store, TaskRecord};

static PROCESS_FACTORY_HOME: LazyLock<PathBuf> = LazyLock::new(|| {
    let dir = std::env::temp_dir().join(format!(
        "factory-config-migrate-process-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("FACTORY_HOME", &dir);
    dir
});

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
    home: PathBuf,
    repo: PathBuf,
    name: String,
    project_id: String,
}

impl Fixture {
    fn new() -> Self {
        let _ = &*PROCESS_FACTORY_HOME;
        let tmp = tempfile::tempdir().unwrap();
        let tmp_path = tmp.path().to_path_buf();
        let home = tmp_path.join("home");
        let repo = tmp_path.join("repo");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["config", "user.name", "Test"]);
        std::fs::write(repo.join("README.md"), "base\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "base"]);
        let name = "mig-project".to_string();
        let project_id = slug::slugify(&name);
        Self {
            _tmp: tmp,
            tmp: tmp_path,
            home,
            repo,
            name,
            project_id,
        }
    }

    fn config_dir(&self) -> PathBuf {
        self.repo.join(".factory")
    }

    fn config_path(&self) -> PathBuf {
        self.config_dir().join("config.toml")
    }

    fn machine_path(&self) -> PathBuf {
        self.home.join("config.toml")
    }

    fn write_config(&self, body: &str) -> String {
        let text = body.replace("{NAME}", &self.name);
        std::fs::create_dir_all(self.config_dir()).unwrap();
        std::fs::write(self.config_path(), &text).unwrap();
        text
    }

    fn write_machine(&self, body: &str) {
        std::fs::create_dir_all(&self.home).unwrap();
        std::fs::write(self.machine_path(), body).unwrap();
    }

    fn cli(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_factory"))
            .current_dir(&self.repo)
            .env("FACTORY_HOME", &self.home)
            .args(args)
            .output()
            .unwrap()
    }

    fn init_project(&self) {
        let out = self.cli(&["init"]);
        assert!(
            out.status.success(),
            "init failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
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

    fn backup_entries(&self) -> Vec<PathBuf> {
        let mut entries = std::fs::read_dir(self.config_dir())
            .unwrap()
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| path.to_string_lossy().contains(".backup"))
            .collect::<Vec<_>>();
        entries.sort();
        entries
    }

    async fn open_store(&self) -> Store {
        Store::open(&self.home.join("factory.db"))
            .await
            .unwrap()
            .with_machine_config_path(self.machine_path())
            .with_credentials(Arc::new(NoCreds))
    }

    fn executor(&self) -> CommandExecutor {
        CommandExecutor::with_machine_config(Arc::new(NoCreds), self.machine_path())
            .with_task_logs_dir(self.tmp.join("task-logs"))
    }

    async fn run_next(&self, store: &Store) -> TaskRecord {
        let claimed = store.claim_next_task().await.unwrap().unwrap();
        let executor: Arc<dyn Executor> = Arc::new(self.executor());
        let orchestrator = Orchestrator::new(store.clone(), Git::new(), executor);
        orchestrator.run_task(claimed.clone()).await.unwrap();
        store.get_task(&claimed.id).await.unwrap().unwrap()
    }
}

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

fn legacy_config(command: &str, description: Option<&str>) -> String {
    let description = description
        .map(|value| format!("description = {value:?}\n"))
        .unwrap_or_default();
    format!(
        r#"[project]
name = "{{NAME}}"
base_branch = "main"

[executor]
{description}command = {command:?}
timeout_seconds = 321
max_attempts = 5

[executor.env]
EXEC_PROFILE = "legacy-profile"
API_TOKEN = "SYNTHETIC_ENV_SECRET_MARKER"

[executor.session]
mode = "persistent"
start_args = '--session-dir="$FACTORY_SESSION_DIR"'
resume_args = '--resume="$FACTORY_SESSION_PATH"'

[executors.named]
description = "Named local"
command = "named-agent --flag='keep quoting'"
timeout_seconds = 11
max_attempts = 2

[validation]
commands = ["true"]
timeout_seconds = 20
runner = "generic"

[permissions]
allow = ["file_write", "git_read", "network"]

[logging]
format = "omp-json"
thoughts = true
tools = false
tool_results = false
validation = false
"#
    )
}

fn global_machine(command: &str) -> String {
    format!(
        r#"[execution]
default_executor = "global"

[executors.global]
command = {command:?}
timeout_seconds = 17
max_attempts = 1
"#
    )
}

#[test]
fn dry_run_reports_preview_without_mutation_backups_or_secret_leaks() {
    let fx = Fixture::new();
    fx.write_machine(&global_machine("global-agent"));
    let original_text = fx.write_config(&legacy_config(
        "agent --api-key=SYNTHETIC_COMMAND_SECRET_MARKER --mode='safe'",
        Some("Legacy local"),
    ));
    fx.init_project();
    std::fs::write(fx.repo.join("spec.md"), "# Spec\n").unwrap();
    let submit = fx.cli(&["submit", "spec.md"]);
    assert!(
        submit.status.success(),
        "submit failed: {}",
        String::from_utf8_lossy(&submit.stderr)
    );
    let before_list = fx.cli(&["list", "--json"]);
    assert!(before_list.status.success());
    let before_bytes = std::fs::read(fx.config_path()).unwrap();
    let before_entries = dir_entries(&fx.config_dir());

    let out = fx.cli(&["config", "migrate", "--dry-run"]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "dry-run failed: {stderr}");
    assert!(stdout.contains("dry-run"), "{stdout}");
    assert!(stdout.contains("proposed alias: legacy"), "{stdout}");
    assert!(stdout.contains("effective default: legacy"), "{stdout}");
    assert!(stdout.contains("conflicts: none"), "{stdout}");
    assert!(stdout.contains("backup: would create"), "{stdout}");
    for marker in [
        "SYNTHETIC_COMMAND_SECRET_MARKER",
        "SYNTHETIC_ENV_SECRET_MARKER",
        "legacy-profile",
        "session-dir",
        "resume=",
        "named-agent",
    ] {
        assert!(!stdout.contains(marker), "leaked {marker}: {stdout}");
        assert!(!stderr.contains(marker), "leaked {marker}: {stderr}");
    }

    assert_eq!(std::fs::read(fx.config_path()).unwrap(), before_bytes);
    assert_eq!(
        std::fs::read_to_string(fx.config_path()).unwrap(),
        original_text
    );
    assert_eq!(dir_entries(&fx.config_dir()), before_entries);
    assert!(fx.backup_entries().is_empty());
    let after_list = fx.cli(&["list", "--json"]);
    assert!(after_list.status.success());
    assert_eq!(after_list.stdout, before_list.stdout);
}

#[test]
fn conversion_creates_byte_identical_protected_backup_and_preserves_effective_settings() {
    let fx = Fixture::new();
    fx.write_machine(&global_machine("global-agent"));
    let original_text = fx.write_config(&legacy_config(
        "agent --api-key=SYNTHETIC_COMMAND_SECRET_MARKER --mode='safe'",
        Some("Legacy local"),
    ));
    fx.init_project();
    let original_bytes = std::fs::read(fx.config_path()).unwrap();
    let before: ProjectConfig = toml::from_str(&original_text).unwrap();
    before.validate().unwrap();
    let legacy_before = before.executor.clone().unwrap();

    let mut perms = std::fs::metadata(fx.config_path()).unwrap().permissions();
    perms.set_mode(0o640);
    std::fs::set_permissions(fx.config_path(), perms).unwrap();

    let out = fx.cli(&["config", "migrate"]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "migrate failed: {stderr}");
    assert!(stdout.contains("proposed alias: legacy"), "{stdout}");
    assert!(stdout.contains("effective default: legacy"), "{stdout}");
    assert!(stdout.contains("conflicts: none"), "{stdout}");
    for marker in [
        "SYNTHETIC_COMMAND_SECRET_MARKER",
        "SYNTHETIC_ENV_SECRET_MARKER",
        "legacy-profile",
    ] {
        assert!(!stdout.contains(marker), "leaked {marker}: {stdout}");
        assert!(!stderr.contains(marker), "leaked {marker}: {stderr}");
    }

    let backups = fx.backup_entries();
    assert_eq!(backups.len(), 1, "{backups:?}");
    let backup = &backups[0];
    let canonical_backup = backup.canonicalize().unwrap();
    assert!(
        stdout.contains(&format!("backup: {}", canonical_backup.display())),
        "{stdout}"
    );
    assert_eq!(std::fs::read(backup).unwrap(), original_bytes);
    assert_eq!(
        std::fs::metadata(backup).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(
        std::fs::metadata(fx.config_path()).unwrap().permissions().mode() & 0o777,
        0o640
    );
    let after = ProjectConfig::load(&fx.repo).unwrap();
    assert!(after.executor.is_none());
    assert_eq!(after.project.default_executor.as_deref(), Some("legacy"));
    assert_eq!(after.executors.get("legacy"), Some(&legacy_before));
    assert_eq!(
        after.executors.get("named"),
        before.executors.get("named")
    );
    assert_eq!(after.project.name, before.project.name);
    assert_eq!(after.project.base_branch, before.project.base_branch);
    assert_eq!(after.validation, before.validation);
    assert_eq!(after.permissions, before.permissions);
    assert_eq!(after.logging, before.logging);

    let machine = MachineConfig::load_from(&fx.machine_path()).unwrap();
    let before_catalog = ExecutorCatalog::new(&before, &machine).unwrap();
    let after_catalog = ExecutorCatalog::new(&after, &machine).unwrap();
    assert_eq!(before_catalog.metadata(), after_catalog.metadata());
    let resolved_before = before_catalog.resolve(None).unwrap();
    let resolved_after = after_catalog.resolve(None).unwrap();
    assert_eq!(resolved_before.alias, "legacy");
    assert_eq!(resolved_after.alias, "legacy");
    assert_eq!(resolved_before.executor, resolved_after.executor);
    assert_eq!(
        resolved_after.executor.session.mode,
        SessionMode::Persistent
    );
    assert_eq!(
        resolved_after.executor.session.resume_args(),
        r#"--resume="$FACTORY_SESSION_PATH""#
    );
    assert_eq!(
        resolved_after.executor.command,
        "agent --api-key=SYNTHETIC_COMMAND_SECRET_MARKER --mode='safe'"
    );
    assert_eq!(
        resolved_after.executor.env.get("EXEC_PROFILE").map(String::as_str),
        Some("legacy-profile")
    );
    assert_eq!(
        after_catalog.resolve(Some("global")).unwrap().alias,
        "global"
    );
}

#[test]
fn explicit_project_default_is_preserved_while_global_default_differs() {
    let fx = Fixture::new();
    fx.write_machine(&global_machine("global-agent"));
    fx.write_config(
        r#"[project]
name = "{NAME}"
default_executor = "named"

[executor]
command = "legacy-agent --run"
timeout_seconds = 42
max_attempts = 3

[executors.named]
description = "Chosen"
command = "named-agent --run"
timeout_seconds = 12
max_attempts = 2
"#,
    );
    fx.init_project();
    let before = ProjectConfig::load(&fx.repo).unwrap();
    let machine = MachineConfig::load_from(&fx.machine_path()).unwrap();
    let before_catalog = ExecutorCatalog::new(&before, &machine).unwrap();
    assert_eq!(before_catalog.resolve(None).unwrap().alias, "named");

    let out = fx.cli(&["config", "migrate"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "migrate failed: {stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("effective default: named"), "{stdout}");
    let after = ProjectConfig::load(&fx.repo).unwrap();
    assert_eq!(after.project.default_executor.as_deref(), Some("named"));
    assert!(after.executor.is_none());
    assert_eq!(after.executors.get("legacy").unwrap().command, "legacy-agent --run");
    let after_catalog = ExecutorCatalog::new(&after, &machine).unwrap();
    assert_eq!(after_catalog.resolve(None).unwrap().alias, "named");
    assert_eq!(before_catalog.metadata(), after_catalog.metadata());
    assert_eq!(fx.backup_entries().len(), 1);
}

#[test]
fn repeat_and_named_only_migrations_are_noops_without_rewrites_or_backups() {
    let fx = Fixture::new();
    fx.write_machine(&global_machine("global-agent"));
    fx.write_config(&legacy_config("legacy-agent --run", None));
    fx.init_project();
    let first = fx.cli(&["config", "migrate"]);
    assert!(
        first.status.success(),
        "first migrate failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let converted = std::fs::read(fx.config_path()).unwrap();
    let backups_after_first = fx.backup_entries();
    assert_eq!(backups_after_first.len(), 1);

    for args in [
        vec!["config", "migrate"],
        vec!["config", "migrate", "--dry-run"],
    ] {
        let out = fx.cli(&args);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(out.status.success(), "{args:?} failed: {stderr}");
        assert!(stdout.contains("no changes needed"), "{stdout}");
        assert!(stdout.contains("already uses [executors.legacy]"), "{stdout}");
        assert!(stdout.contains("effective default: legacy"), "{stdout}");
        assert_eq!(std::fs::read(fx.config_path()).unwrap(), converted);
        assert_eq!(fx.backup_entries(), backups_after_first);
    }

    // Named-only project: no [executor] and no [executors.legacy].
    let fx = Fixture::new();
    fx.write_machine(&global_machine("global-agent"));
    let named_only = fx.write_config(
        r#"[project]
name = "{NAME}"
default_executor = "alpha"

[executors.alpha]
description = "Alpha"
command = "alpha-agent --run"
timeout_seconds = 9
max_attempts = 2
"#,
    );
    fx.init_project();
    for args in [
        vec!["config", "migrate", "--dry-run"],
        vec!["config", "migrate"],
    ] {
        let out = fx.cli(&args);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(out.status.success(), "{args:?} failed: {stderr}");
        assert!(stdout.contains("no changes needed"), "{stdout}");
        assert!(stdout.contains("no legacy [executor] section"), "{stdout}");
        assert!(stdout.contains("effective default: alpha"), "{stdout}");
        assert_eq!(std::fs::read_to_string(fx.config_path()).unwrap(), named_only);
        assert!(fx.backup_entries().is_empty());
    }
}

#[test]
fn invalid_and_conflicting_configs_fail_actionably_without_secret_leaks() {
    // Conflict between [executor] and [executors.legacy].
    let fx = Fixture::new();
    fx.write_machine(&global_machine("global-agent"));
    fx.write_config(&legacy_config(
        "legacy-agent --token=SYNTHETIC_CONFLICT_SECRET",
        None,
    ));
    fx.init_project();
    let conflicting = format!(
        "{}\n[executors.legacy]\ncommand = \"other-agent --token=SYNTHETIC_CONFLICT_OTHER\"\n",
        std::fs::read_to_string(fx.config_path()).unwrap()
    );
    std::fs::write(fx.config_path(), &conflicting).unwrap();
    let original = std::fs::read(fx.config_path()).unwrap();
    for args in [
        vec!["config", "migrate", "--dry-run"],
        vec!["config", "migrate"],
    ] {
        let out = fx.cli(&args);
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(out.status.code(), Some(2), "{args:?} stderr: {stderr}");
        assert!(stderr.contains("conflicting executor definitions"), "{stderr}");
        assert!(stderr.contains("[executors.legacy]"), "{stderr}");
        assert!(!stderr.contains("SYNTHETIC_CONFLICT"), "{stderr}");
        assert_eq!(std::fs::read(fx.config_path()).unwrap(), original);
        assert!(fx.backup_entries().is_empty());
    }

    // Invalid setting, marker in command must not be echoed.
    let fx = Fixture::new();
    fx.write_machine(&global_machine("global-agent"));
    fx.write_config(&legacy_config("legacy-agent --run", None));
    fx.init_project();
    fx.write_config(
        r#"[project]
name = "{NAME}"

[executor]
command = "agent --token=SYNTHETIC_SETTING_SECRET"
max_attempts = 0
"#,
    );
    let invalid = std::fs::read(fx.config_path()).unwrap();
    let out = fx.cli(&["config", "migrate"]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("max_attempts"), "{stderr}");
    assert!(!stderr.contains("SYNTHETIC_SETTING_SECRET"), "{stderr}");
    assert_eq!(std::fs::read(fx.config_path()).unwrap(), invalid);
    assert!(fx.backup_entries().is_empty());

    // Malformed TOML including a sensitive value: parser snippets must not leak.
    let fx = Fixture::new();
    fx.write_machine(&global_machine("global-agent"));
    fx.write_config(&legacy_config("legacy-agent --run", None));
    fx.init_project();
    let malformed = r#"[project]
name = "mig-project"

[executor]
command = "agent --token=SYNTHETIC_PARSE_SECRET
"#;
    std::fs::write(fx.config_path(), malformed).unwrap();
    let out = fx.cli(&["config", "migrate"]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("invalid TOML configuration"), "{stderr}");
    assert!(!stderr.contains("SYNTHETIC_PARSE_SECRET"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(fx.config_path()).unwrap(),
        malformed
    );
    assert!(fx.backup_entries().is_empty());

    // Missing source.
    let fx = Fixture::new();
    fx.write_machine(&global_machine("global-agent"));
    fx.write_config(&legacy_config("legacy-agent --run", None));
    fx.init_project();
    std::fs::remove_file(fx.config_path()).unwrap();
    let out = fx.cli(&["config", "migrate"]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("not found"), "{stderr}");
    assert!(!fx.config_path().exists());
    assert!(fx.backup_entries().is_empty());
}

#[test]
fn stale_plan_refuses_to_overwrite_a_competing_edit() {
    let fx = Fixture::new();
    fx.write_machine(&global_machine("global-agent"));
    fx.write_config(&legacy_config("legacy-agent --run", None));
    fx.init_project();
    let machine = MachineConfig::load_from(&fx.machine_path()).unwrap();
    let plan = ConfigMigrationPlan::plan_project(&fx.repo, &machine).unwrap();
    assert_eq!(plan.proposed_alias(), Some("legacy"));

    let edited = std::fs::read_to_string(fx.config_path())
        .unwrap()
        .replace("max_attempts = 5", "max_attempts = 7");
    std::fs::write(fx.config_path(), &edited).unwrap();
    let err = plan.apply().unwrap_err().to_string();
    assert!(err.contains("changed concurrently"), "{err}");
    assert_eq!(std::fs::read_to_string(fx.config_path()).unwrap(), edited);
    assert!(fx.backup_entries().is_empty());
}

#[tokio::test]
async fn failed_task_and_paused_session_continue_with_legacy_backend_after_conversion() {
    let fx = Fixture::new();
    let legacy_log = fx.tmp.join("legacy.log");
    let other_log = fx.tmp.join("other.log");
    let fail_flag = fx.tmp.join("fail-now");
    std::fs::write(&fail_flag, "fail\n").unwrap();
    let legacy_script = fx.script(
        "legacy.sh",
        &format!(
            r#"#!/bin/sh
printf 'LEGACY TASK=%s ARGS=%s TAG=%s\n' "$FACTORY_TASK_ID" "$*" "$LEGACY_TAG" >> {legacy_log}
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
if [ -n "$resume_path" ] && [ ! -f "$resume_path" ]; then
  echo missing-session >&2
  exit 9
fi
if [ -f {fail_flag} ]; then
  exit 0
fi
printf 'ok\n' > ok.txt
"#,
            legacy_log = shell_quote(&legacy_log.to_string_lossy()),
            fail_flag = shell_quote(&fail_flag.to_string_lossy()),
        ),
    );
    let other_script = fx.script(
        "other.sh",
        &format!(
            "#!/bin/sh\nprintf 'OTHER TASK=%s\\n' \"$FACTORY_TASK_ID\" >> {}\ncat >/dev/null\nprintf 'ok\\n' > ok.txt\n",
            shell_quote(&other_log.to_string_lossy())
        ),
    );
    fx.write_machine(&format!(
        r#"[execution]
default_executor = "other"

[executors.other]
command = {other_command:?}
timeout_seconds = 30
max_attempts = 1
"#,
        other_command = Fixture::command(&other_script),
    ));
    let legacy_command = Fixture::command(&legacy_script);
    fx.write_config(&format!(
        r#"[project]
name = "{{NAME}}"

[executor]
command = {legacy_command:?}
timeout_seconds = 30
max_attempts = 2
env = {{ LEGACY_TAG = "legacy-env" }}

[executor.session]
mode = "persistent"
start_args = '--session-dir="$FACTORY_SESSION_DIR"'
resume_args = '--resume="$FACTORY_SESSION_PATH"'

[validation]
commands = ["test -f ok.txt"]
timeout_seconds = 10

[permissions]
allow = ["file_write", "network", "subprocess"]
"#,
    ));
    fx.init_project();
    let before = ProjectConfig::load(&fx.repo).unwrap();
    let legacy_definition = before.executor.clone().unwrap();
    let before_fingerprint = session_fingerprint(&legacy_definition);

    let store = fx.open_store().await;
    let projects = Projects::new(&store);
    // Submitted first so it is the next claimed task during the
    // pre-conversion failure run.
    let retryable = projects
        .submit(&fx.project_id, "Retryable failure", "# Retryable\n")
        .await
        .unwrap();
    assert_eq!(retryable.executor_alias.as_deref(), Some("legacy"));

    let assigned = projects
        .submit(&fx.project_id, "Assigned legacy", "# Assigned\n")
        .await
        .unwrap();
    assert_eq!(assigned.executor_alias.as_deref(), Some("legacy"));

    let unassigned = store
        .insert_task(&NewTask {
            id: "TASK-OLD-1".to_string(),
            project_id: fx.project_id.clone(),
            title: "Pending unassigned".to_string(),
            specification: "# Pending\n".to_string(),
        })
        .await
        .unwrap();
    assert_eq!(unassigned.executor_alias, None);

    let restored_session = fx.tmp.join("restored-session.txt");
    std::fs::write(&restored_session, "saved conversation\n").unwrap();
    let paused = projects
        .submit(&fx.project_id, "Paused with session", "# Paused\n")
        .await
        .unwrap();
    sqlx::query("UPDATE tasks SET session_id = ? WHERE id = ?")
        .bind(restored_session.to_string_lossy().to_string())
        .bind(&paused.id)
        .execute(store.pool())
        .await
        .unwrap();
    store
        .record_event(
            &paused.id,
            "session_backend",
            &format!("alias=legacy backend={before_fingerprint}"),
        )
        .await
        .unwrap();
    lifecycle::pause(&store, &paused.id).await.unwrap();

    // Pre-conversion execution of the retryable task exhausts validation and
    // leaves a recorded legacy session.
    let failed = fx.run_next(&store).await;
    assert_eq!(failed.id, retryable.id);
    assert_eq!(failed.outcome.as_deref(), Some("EXHAUSTED"));
    assert_eq!(failed.executor_alias.as_deref(), Some("legacy"));
    assert!(failed.session_id.is_some());
    let legacy_lines_before = log_lines(&legacy_log);
    assert_eq!(legacy_lines_before.len(), 2, "{legacy_lines_before:?}");
    assert!(legacy_lines_before.iter().all(|line| line.contains("TAG=legacy-env")));
    assert!(log_lines(&other_log).is_empty());

    let out = fx.cli(&["config", "migrate"]);
    assert!(
        out.status.success(),
        "migrate failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fx.backup_entries().len(), 1);

    // Paused task resumes with its recorded persistent session and converted
    // legacy executor; pending unassigned and assigned legacy tasks run too.
    // Clear the failure flag so these post-conversion runs can pass validation.
    std::fs::remove_file(&fail_flag).unwrap();
    lifecycle::resume(&store, &paused.id).await.unwrap();
    let mut outcomes = Vec::new();
    for _ in 0..3 {
        let claimed = store.claim_next_task().await.unwrap().unwrap();
        outcomes.push(claimed.id.clone());
        let executor: Arc<dyn Executor> = Arc::new(fx.executor());
        let orchestrator = Orchestrator::new(store.clone(), Git::new(), executor);
        orchestrator
            .run_task(claimed.clone())
            .await
            .unwrap();
        let done = store.get_task(&claimed.id).await.unwrap().unwrap();
        assert_eq!(
            done.outcome.as_deref(),
            Some("SUCCEEDED"),
            "task {} failed: {:?}",
            done.id,
            done.failure_detail
        );
        assert_eq!(done.executor_alias.as_deref(), Some("legacy"));
    }
    outcomes.sort();
    let mut expected = vec![
        assigned.id.clone(),
        unassigned.id.clone(),
        paused.id.clone(),
    ];
    expected.sort();
    assert_eq!(outcomes, expected);

    let paused_after = store.get_task(&paused.id).await.unwrap().unwrap();
    assert_eq!(paused_after.executor_alias.as_deref(), Some("legacy"));
    assert_eq!(
        paused_after.session_id.as_deref(),
        Some(restored_session.to_string_lossy().as_ref())
    );
    let unassigned_after = store.get_task(&unassigned.id).await.unwrap().unwrap();
    assert_eq!(unassigned_after.executor_alias.as_deref(), Some("legacy"));

    let lines = log_lines(&legacy_log);
    let paused_lines: Vec<_> = lines
        .iter()
        .filter(|line| line.contains(&format!("TASK={}", paused.id)))
        .collect();
    assert_eq!(paused_lines.len(), 1, "{paused_lines:?}");
    assert!(paused_lines[0].contains("--resume="), "{}", paused_lines[0]);
    assert!(
        paused_lines[0].contains(restored_session.to_string_lossy().as_ref()),
        "{}",
        paused_lines[0]
    );
    assert!(log_lines(&other_log).is_empty());

    // Retryable pre-conversion task retries after conversion on the same legacy
    // backend, with a fresh session, and never switches to the global default.
    let retried = lifecycle::retry(&store, &retryable.id).await.unwrap();
    assert_eq!(retried.executor_alias.as_deref(), Some("legacy"));
    let recovered = fx.run_next(&store).await;
    assert_eq!(recovered.id, retryable.id);
    assert_eq!(recovered.outcome.as_deref(), Some("SUCCEEDED"));
    assert_eq!(recovered.executor_alias.as_deref(), Some("legacy"));
    let all_lines = log_lines(&legacy_log);
    let retry_lines: Vec<_> = all_lines
        .iter()
        .filter(|line| line.contains(&format!("TASK={}", retryable.id)))
        .collect();
    assert_eq!(retry_lines.len(), 3, "{retry_lines:?}");
    assert!(retry_lines.last().unwrap().contains("--session-dir="), "{retry_lines:?}");
    assert!(retry_lines.last().unwrap().contains("TAG=legacy-env"));
    assert!(log_lines(&other_log).is_empty());
}

#[cfg(unix)]
#[test]
fn read_only_project_directory_fails_backup_before_replacement() {
    let fx = Fixture::new();
    fx.write_machine(&global_machine("global-agent"));
    let original = fx.write_config(&legacy_config("legacy-agent --run", None));
    fx.init_project();
    let dir = fx.config_dir();
    let metadata = std::fs::metadata(&dir).unwrap();
    let mut readonly = metadata.permissions();
    readonly.set_mode(0o555);
    std::fs::set_permissions(&dir, readonly).unwrap();
    let probe = dir.join(".write-probe");
    let enforced = std::fs::write(&probe, "x").is_err();
    if !enforced {
        let _ = std::fs::remove_file(&probe);
        let mut writable = std::fs::metadata(&dir).unwrap().permissions();
        writable.set_mode(0o755);
        std::fs::set_permissions(&dir, writable).unwrap();
        return;
    }
    let out = fx.cli(&["config", "migrate"]);
    let mut writable = std::fs::metadata(&dir).unwrap().permissions();
    writable.set_mode(0o755);
    std::fs::set_permissions(&dir, writable).unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("cannot create backup"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(fx.config_path()).unwrap(),
        original
    );
    assert!(fx.backup_entries().is_empty());
}

fn dir_entries(dir: &Path) -> Vec<String> {
    let mut entries = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|e| e.file_name().to_string_lossy().to_string()))
        .collect::<Vec<_>>();
    entries.sort();
    entries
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

fn session_fingerprint(executor: &ExecutorSection) -> String {
    let mut material = String::new();
    material.push_str(executor.command.trim_end());
    material.push('\0');
    material.push_str(executor.session.start_args());
    material.push('\0');
    material.push_str(executor.session.resume_args());
    material.push('\0');
    for (key, value) in &executor.env {
        material.push_str(key);
        material.push('=');
        material.push_str(value);
        material.push('\0');
    }
    let mut hash = 0xcbf29ce484222325u64;
    for byte in material.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}
