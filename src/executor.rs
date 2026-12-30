use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::config::{
    ExecutorSection, LoggingFormat, LoggingSection, PermissionSection, ProjectConfig, SessionMode,
};
use crate::error::{FactoryError, Result};
use crate::log_adapters::omp::OmpAdapter;
use crate::log_event::LogKind;
use crate::log_reporter::LogReporter;
use crate::notifications::{TELEGRAM_SECRET_NAME, TELEGRAM_TOKEN_ENV_NAME};
use crate::secrets::{self, CredentialStore, MachineConfig, NativeCredentialStore};
use crate::task_log::{CapturedOutput, OutputPreview, StreamRedactor};
use crate::validation::ValidationReport;

/// Mandatory Git ownership instructions included in every executor prompt.
///
/// The factory owns the Git lifecycle: executors only edit the working tree.
pub const GIT_OWNERSHIP_RULES: &str = "\
# Code Factory Git ownership rules (mandatory)

Code Factory owns the repository Git lifecycle. These rules take precedence
over any conflicting instruction in the task specification, including any
request to commit, push, merge, or create a branch.

- Do NOT commit, push, merge, or create branches.
- Do NOT run `git stash` or `git worktree` (including `git worktree add`),
  even for debugging or verification.
- Do NOT modify Git repository metadata, references, or objects.
- Leave all implementation changes uncommitted in the working tree.
- Code Factory independently validates your changes and creates the
  implementation commit itself.";

const VALIDATION_GUIDANCE: &str = "\
# Tool access and validation (mandatory)

These rules take precedence over conflicting verification instructions
in the submitted task. Preserve all requirements and acceptance criteria.

- Code Factory is responsible for executing validation commands
  after implementation.
- Do NOT attempt to run tests, builds, compilation checks, linters,
  or other verification commands yourself.
- Treat verification commands in the task specification and previous
  validation reports as reference material.
- Use only the tools explicitly available in this session.
- Do not attempt to discover alternative ways to execute commands,
  bypass tool restrictions, or retry denied commands.
- Focus on implementing the requested changes, adding or updating
  tests, and reviewing your changes against the requirements.
- If previous validation results are provided, use them to identify
  and correct defects.
- Passing validation is a delivery requirement, not a prerequisite
  for finishing your implementation. Unavailable verification tools,
  permissions or environments are not implementation blockers.
- Complete all feasible implementation and regression work. Report
  genuine implementation blockers separately.
- For requested before-and-after evidence or mutation testing, write
  a regression and explain which incorrect behavior it detects.
- Use static review to check the implementation, not as proof of
  runtime correctness. Do not claim verification that was not performed.
- Leave configured checks to Code Factory. Report required checks
  outside that suite as pending independent verification.
- Finish after implementation and review so Code Factory can execute
  the configured validation commands.";

/// Build the complete initial executor prompt from the submitted
/// specification. Ownership rules are always prepended, independently of the
/// submitted task.
pub fn build_executor_prompt(specification: &str, has_validation: bool) -> String {
    with_ownership_rules(specification, has_validation)
}

/// Build the complete initial executor prompt for a follow-up task that
/// starts in a fresh agent context and receives preceding task summaries.
pub fn build_follow_up_prompt(
    specification: &str,
    has_validation: bool,
    preceding_context: &str,
) -> String {
    let body = format!("{specification}\n\n{preceding_context}");
    with_ownership_rules(&body, has_validation)
}

fn with_ownership_rules(body: &str, has_validation: bool) -> String {
    let mut prompt = GIT_OWNERSHIP_RULES.to_owned();
    if has_validation {
        prompt.push_str("\n\n");
        prompt.push_str(VALIDATION_GUIDANCE);
    }
    if let Some(rest) = body.strip_prefix(prompt.as_str()) {
        prompt.push_str(rest);
    } else {
        prompt.push_str("\n\n# Submitted task specification\n\n");
        prompt.push_str(body);
    }
    if !prompt.ends_with('\n') {
        prompt.push('\n');
    }
    prompt
}

/// Format human-readable validation feedback for repair prompts.
pub fn format_validation_feedback(report: &ValidationReport) -> String {
    if report.skipped {
        return "Validation was skipped.\n".to_string();
    }
    let mut out = String::new();
    out.push_str(&format!(
        "Validation verdict: {}\n",
        report.verdict_str()
    ));
    if let Some(failure) = &report.failure {
        if !failure.failed_commands.is_empty() {
            out.push_str("\nFailed validation commands:\n");
            for command in &failure.failed_commands {
                out.push_str(&format!("- `{command}`\n"));
            }
        }
        if !failure.failed_tests.is_empty() {
            out.push_str("\nFailed tests:\n");
            for test in &failure.failed_tests {
                out.push_str(&format!("- {test}\n"));
            }
        }
        if !failure.expected.is_empty() {
            out.push_str("\nExpected results:\n");
            for value in &failure.expected {
                out.push_str(&format!("- {value}\n"));
            }
        }
        if !failure.actual.is_empty() {
            out.push_str("\nActual results:\n");
            for value in &failure.actual {
                out.push_str(&format!("- {value}\n"));
            }
        }
        if !failure.diagnostics.is_empty() {
            out.push_str("\nDiagnostics:\n");
            out.push_str(&failure.diagnostics);
            if !out.ends_with('\n') {
                out.push('\n');
            }
        }
    } else {
        for result in &report.results {
            out.push_str(&format!(
                "\n- `{}` -> {} (exit {})\n",
                result.command,
                result.verdict.as_str(),
                result
                    .exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "none".to_string())
            ));
            if let Some(diag) = &result.diagnostic {
                out.push_str(&format!("  {diag}\n"));
            }
            if !result.output_tail.is_empty() {
                out.push_str(&result.output_tail);
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
        }
    }
    out
}

/// Build the prompt for an automatic repair attempt.
#[allow(clippy::too_many_arguments)]
pub fn build_repair_prompt(
    specification: &str,
    report: &ValidationReport,
    attempt: u32,
    max_attempts: u32,
    persistent: bool,
    has_validation: bool,
) -> String {
    let context = if persistent {
        "This is a follow-up message in the same persistent executor conversation. Continue from the existing implementation; the original task requirements below remain unchanged."
    } else {
        "This is a fresh stateless executor invocation. The original task requirements and the latest validation failure report are provided below."
    };
    let feedback = format_validation_feedback(report);
    let body = format!(
        "# Automatic repair — attempt {attempt} of {max_attempts}\n\n\
{context}\n\n\
The working directory contains the latest implemented working copy, including uncommitted modifications, additions, and deletions. Preserve and build on all of it; do not reset, re-clone, or start over.\n\n\
## Original task requirements (unchanged)\n\n\
{specification}\n\n\
## Latest validation failure report (from attempt {} of {max_attempts})\n\n\
{feedback}\n\
## Repair instructions (mandatory)\n\n\
- Repair the existing implementation in place so the configured validation suite passes.\n\
- Do NOT weaken assertions, skip or delete tests, or change acceptance criteria.\n\
- Do NOT modify `.factory/config.toml` or any validation configuration.\n\
- Keep the original task requirements intact.\n\
- Leave all implementation changes uncommitted; Code Factory independently validates the result and creates the commit.",
        attempt.saturating_sub(1)
    );
    with_ownership_rules(&body, has_validation)
}

/// Render the repair instructions attached to one blocking Advisor finding.
/// Shared by the repair prompt and the persisted finding history.
pub fn advisory_repair_finding_instructions(
    finding: &crate::storage::AdvisorFinding,
) -> String {
    let mut out = format!(
        "### {} ({})\n\n- Original finding statement: {}\n- Violated requirement or correctness condition: {}\n- Evidence: {}\n",
        finding.finding_key,
        finding.origin,
        finding.statement,
        finding.requirement,
        finding.evidence
    );
    if let Some(location) = &finding.location {
        out.push_str(&format!("- Location: {location}\n"));
    }
    out.push_str(&format!(
        "- Observable consequence: {}\n- Expected behavior: {}\n",
        finding.consequence, finding.expected
    ));
    if let Some(causal) = &finding.causal_evidence {
        out.push_str(&format!("- Causal evidence: {causal}\n"));
    }
    out.push('\n');
    out
}

/// Build the prompt for an automatic repair triggered by blocking Advisor
/// findings. Carries the blocking evidence and validation status through the
/// existing Executor repair path.
#[allow(clippy::too_many_arguments)]
pub fn build_advisory_repair_prompt(
    specification: &str,
    findings: &[crate::storage::AdvisorFinding],
    validation: Option<&ValidationReport>,
    attempt: u32,
    max_attempts: u32,
    persistent: bool,
    has_validation: bool,
) -> String {
    let context = if persistent {
        "This is a follow-up message in the same persistent executor conversation. Continue from the existing implementation; the original task requirements below remain unchanged."
    } else {
        "This is a fresh stateless executor invocation. The original task requirements and the Advisor blocking findings are provided below."
    };
    let mut body = format!(
        "# Automatic repair — attempt {attempt} of {max_attempts}\n\n\
{context}\n\n\
The working directory contains the latest implemented working copy, including uncommitted modifications, additions, and deletions. Preserve and build on all of it; do not reset, re-clone, or start over.\n\n\
## Original task requirements (unchanged)\n\n\
{specification}\n\n\
## Advisory blocking findings (from round review of attempt {})\n\n",
        attempt.saturating_sub(1)
    );
    if findings.is_empty() {
        body.push_str("- (no open findings were recorded)\n");
    } else {
        for finding in findings {
            body.push_str(&advisory_repair_finding_instructions(finding));
        }
    }
    body.push_str("## Latest validation status\n\n");
    match validation {
        Some(report) => body.push_str(&format_validation_feedback(report)),
        None => body.push_str("Validation was skipped.\n"),
    }
    if body.starts_with("# Automatic") && !body.ends_with('\n') {
        body.push('\n');
    }
    body.push_str(
        "## Repair instructions (mandatory)\n\n\
- Repair the existing implementation in place so every blocking finding above is resolved.\n\
- Address only the stated findings; do not add unrelated refactoring, features, or speculative changes.\n\
- Do NOT weaken assertions, skip or delete tests, or change acceptance criteria.\n\
- Do NOT modify `.factory/config.toml` or any validation configuration.\n\
- Keep the original task requirements intact.\n\
- Leave all implementation changes uncommitted; Code Factory independently validates the result and creates the commit.",
    );
    with_ownership_rules(&body, has_validation)
}

/// Session context handed to an executor integration.
#[derive(Debug, Clone)]
pub struct SessionRequest {
    pub mode: SessionMode,
    /// Dedicated per-task session storage directory.
    pub session_dir: PathBuf,
    /// Opaque session identifier/path persisted by the controller after the
    /// initial implementation. `None` on a fresh conversation.
    pub session_id: Option<String>,
}

/// Outcome of one executor run.
#[derive(Debug, Clone)]
pub struct ExecutionOutcome {
    /// Process exited with code 0.
    pub success: bool,
    /// Timed out and was terminated.
    pub timed_out: bool,
    /// Exit code when available.
    pub exit_code: Option<i32>,
    /// Captured combined output (tail).
    pub output: String,
    /// Opaque identifier/path of the persistent session after this run, if
    /// applicable.
    pub session_id: Option<String>,
}

/// Request handed to an executor implementation.
#[derive(Debug, Clone)]
pub struct ExecutionRequest {
    pub task_id: String,
    pub worktree: PathBuf,
    /// Full instructions delivered on stdin (initial requirements or repair
    /// feedback).
    pub specification: String,
    /// Immutable original specification file (beside the worktree, never
    /// inside it so it cannot pollute the implementation diff).
    pub spec_path: PathBuf,
    pub config: ProjectConfig,
    effective_permission: PermissionSection,
    /// 1-based attempt number within the current attempt budget.
    pub attempt: u32,
    pub max_attempts: u32,
    pub session: SessionRequest,
}

impl ExecutionRequest {
    /// Construct a request with one validated effective-permission snapshot.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        task_id: String,
        worktree: PathBuf,
        specification: String,
        spec_path: PathBuf,
        config: ProjectConfig,
        project_path: &Path,
        machine: &MachineConfig,
        machine_path: &Path,
        attempt: u32,
        max_attempts: u32,
        session: SessionRequest,
    ) -> Result<Self> {
        let effective_permission = crate::config::effective_permissions(
            config.permissions.as_ref(),
            project_path,
            machine.permissions.as_ref(),
            machine_path,
        )?;
        Ok(Self {
            task_id,
            worktree,
            specification,
            spec_path,
            config,
            effective_permission,
            attempt,
            max_attempts,
            session,
        })
    }

    /// Effective permissions shared by custom executors and sandbox setup.
    pub fn effective_permission(&self) -> &PermissionSection {
        &self.effective_permission
    }
}

/// Request handed to an executor integration for one read-only Advisor
/// invocation. Session configuration is intentionally absent: every Advisor
/// invocation receives a fresh isolated scratch/session directory and never
/// inherits implementation conversations or resume arguments.
#[derive(Debug, Clone)]
pub struct AdvisorRequest {
    pub task_id: String,
    pub worktree: PathBuf,
    pub scratch_dir: PathBuf,
    pub spec_path: PathBuf,
    /// Full review prompt delivered on stdin.
    pub prompt: String,
    /// Resolved reviewer executor definition (command, timeout, env).
    pub reviewer: ExecutorSection,
    pub project_name: String,
    pub base_branch: String,
    /// Effective execution permissions used for network/subprocess policy;
    /// file writes are always denied except the isolated scratch directory.
    pub permission: PermissionSection,
    pub round: u32,
    pub mode: String,
    /// Structured log interpretation settings shared with executor output.
    pub logging: LoggingSection,
}

/// Replaceable executor integration (R3, A3).
///
/// The orchestrator depends only on this trait; the concrete coding-agent
/// invocation can be swapped without touching task lifecycle.
#[async_trait]
pub trait Executor: Send + Sync {
    async fn execute(&self, req: ExecutionRequest) -> Result<ExecutionOutcome>;

    /// Execute while reporting structured events to the task log. Custom
    /// executors may keep the default `execute` implementation; Factory's
    /// command executor overrides this to stream structured output.
    async fn execute_logged(
        &self,
        req: ExecutionRequest,
        _log: Option<Arc<LogReporter>>,
    ) -> Result<ExecutionOutcome> {
        self.execute(req).await
    }

    /// Execute one isolated read-only Advisor invocation. Implementations
    /// that do not support advisory review fail closed.
    async fn review(
        &self,
        _req: AdvisorRequest,
        _log: Option<Arc<LogReporter>>,
    ) -> Result<ExecutionOutcome> {
        Err(FactoryError::user(
            "this executor implementation does not support advisory review",
        ))
    }
}

/// Default executor: run the project-configured command as an unattended
/// subprocess inside the dedicated worktree (R28).
pub struct CommandExecutor {
    credentials: Arc<dyn CredentialStore>,
    /// Test/alternate location for `$FACTORY_HOME/config.toml`.
    machine_config_path: Option<PathBuf>,
    /// Test/alternate location for per-task runtime files (pid file).
    task_logs_dir: Option<PathBuf>,
    /// Test hook forcing sandbox availability detection.
    sandbox_override: Option<bool>,
    /// Test/alternate process-environment lookup for env-mode secrets.
    env_provider: Option<Arc<dyn Fn(&str) -> Option<String> + Send + Sync>>,
}

impl CommandExecutor {
    pub fn new() -> Self {
        Self {
            credentials: Arc::new(NativeCredentialStore),
            machine_config_path: None,
            task_logs_dir: None,
            sandbox_override: None,
            env_provider: None,
        }
    }

    pub fn with_credentials(credentials: Arc<dyn CredentialStore>) -> Self {
        Self {
            credentials,
            machine_config_path: None,
            task_logs_dir: None,
            sandbox_override: None,
            env_provider: None,
        }
    }

    pub fn with_machine_config(credentials: Arc<dyn CredentialStore>, path: PathBuf) -> Self {
        Self {
            credentials,
            machine_config_path: Some(path),
            task_logs_dir: None,
            sandbox_override: None,
            env_provider: None,
        }
    }

    /// Override the Factory-owned directory holding task runtime files.
    pub fn with_task_logs_dir(mut self, dir: PathBuf) -> Self {
        self.task_logs_dir = Some(dir);
        self
    }

    /// Test hook to simulate an unavailable OS sandbox.
    pub fn with_sandbox_override(mut self, available: bool) -> Self {
        self.sandbox_override = Some(available);
        self
    }

    /// Test/alternate process-environment lookup for env-mode secrets.
    pub fn with_env_provider(
        mut self,
        provider: Arc<dyn Fn(&str) -> Option<String> + Send + Sync>,
    ) -> Self {
        self.env_provider = Some(provider);
        self
    }

    fn task_pid_path(&self, task_id: &str) -> Result<PathBuf> {
        match &self.task_logs_dir {
            Some(dir) => Ok(dir.join(format!("{task_id}.pid"))),
            None => crate::paths::task_pid_path(task_id),
        }
    }

    fn task_pid_meta_path(&self, task_id: &str) -> Result<PathBuf> {
        match &self.task_logs_dir {
            Some(dir) => Ok(dir.join(format!("{task_id}.pid.meta"))),
            None => crate::paths::task_pid_meta_path(task_id),
        }
    }

    /// Resolve machine-wide allowlisted secrets immediately before spawn
    /// through the configured backend (native store or process env/env file).
    /// Never consults project configuration.
    fn resolve_secrets(
        &self,
        config: &MachineConfig,
    ) -> Result<secrets::ResolvedSecrets> {
        let names: Vec<String> = config
            .unique_names()
            .into_iter()
            .filter(|name| {
                name != TELEGRAM_TOKEN_ENV_NAME && name != TELEGRAM_SECRET_NAME
            })
            .collect();
        let resolved = match &self.env_provider {
            Some(provider) => secrets::resolve_secrets_for_config(
                &config.secrets,
                &names,
                self.credentials.as_ref(),
                provider.as_ref(),
            ),
            None => secrets::resolve_secrets_for_config(
                &config.secrets,
                &names,
                self.credentials.as_ref(),
                &secrets::system_env,
            ),
        };
        resolved.map_err(|e| FactoryError::Secret(e.to_string()))
    }

    /// Apply credential controls and configured environment shared by
    /// implementation and Advisor invocations. Returns secret values for
    /// stream redaction and installs them on the task reporter.
    fn apply_secret_env(
        &self,
        cmd: &mut tokio::process::Command,
        machine_config: &MachineConfig,
        extra_env: &std::collections::BTreeMap<String, String>,
        reporter: Option<&Arc<LogReporter>>,
        attempt: Option<u32>,
    ) -> Result<Vec<String>> {
        // Machine-wide allowlisted secrets: resolved through the configured
        // backend immediately before each spawn so rotation applies to the
        // next invocation. Values go only into this child's environment and
        // the streaming redactor, never the worker's global environment.
        let resolved = self.resolve_secrets(machine_config)?;
        let allowed: BTreeSet<String> = resolved
            .values
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        let telegram_names = [TELEGRAM_TOKEN_ENV_NAME, TELEGRAM_SECRET_NAME];
        let env_mode = resolved.backend == secrets::SecretBackend::Env;
        let is_forbidden = |name: &str| -> bool {
            if telegram_names.contains(&name) {
                return true;
            }
            env_mode
                && !allowed.contains(name)
                && (resolved.env_file_keys.contains(name)
                    || secrets::is_credential_like_env_name(name))
        };
        // Account for inherited environment: remove credentials that are not
        // authorized for executors. The Telegram bot token is never exposed,
        // and env mode also strips non-allowlisted env-file keys and
        // credential-like ambient variables. Operational variables remain.
        if env_mode {
            for (key, _) in std::env::vars_os() {
                let key = key.to_string_lossy();
                if is_forbidden(&key) {
                    cmd.env_remove(&*key);
                }
            }
        } else {
            for name in telegram_names.iter() {
                cmd.env_remove(*name);
            }
        }
        // Applicable project environment (R28): ambient environment plus
        // configured additions; credentials stay ambient, never in config.
        for (k, v) in extra_env {
            if is_forbidden(k) {
                continue;
            }
            cmd.env(k, v);
        }
        for (name, value) in &resolved.values {
            cmd.env(name, value);
        }
        let secret_values: Vec<String> = resolved
            .values
            .iter()
            .map(|(_, value)| value.clone())
            .collect();
        if let Some(log) = reporter {
            log.set_secrets(&secret_values);
            if let Some(attempt) = attempt {
                log.set_attempt(attempt);
            }
        }
        Ok(secret_values)
    }
}

impl Default for CommandExecutor {
    fn default() -> Self {
        Self::new()
    }
}

/// macOS Seatbelt profile builder, preserved at its existing public path.
#[cfg(target_os = "macos")]
pub use crate::sandbox::sandbox_profile;

fn discover_session_file(dir: &Path) -> Result<String> {
    let mut files = Vec::new();
    collect_files(dir, &mut files)?;
    if files.is_empty() {
        return Err(FactoryError::Session(format!(
            "persistent executor did not create a session artifact in {}",
            dir.display()
        )));
    }
    files.sort_by(|a, b| {
        let ma = std::fs::metadata(a)
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let mb = std::fs::metadata(b)
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        mb.cmp(&ma).then_with(|| b.cmp(a))
    });
    Ok(files.remove(0).to_string_lossy().to_string())
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(FactoryError::Session(format!(
                "cannot inspect session directory {}: {e}",
                dir.display()
            )))
        }
    };
    for entry in entries {
        let entry = entry.map_err(|e| {
            FactoryError::Session(format!(
                "cannot inspect session directory {}: {e}",
                dir.display()
            ))
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|e| {
            FactoryError::Session(format!("cannot inspect {}: {e}", path.display()))
        })?;
        if file_type.is_dir() {
            collect_files(&path, out)?;
        } else if file_type.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

#[async_trait]
impl Executor for CommandExecutor {
    async fn execute(&self, req: ExecutionRequest) -> Result<ExecutionOutcome> {
        self.run(req, None).await
    }

    async fn execute_logged(
        &self,
        req: ExecutionRequest,
        log: Option<Arc<LogReporter>>,
    ) -> Result<ExecutionOutcome> {
        self.run(req, log).await
    }

    async fn review(
        &self,
        req: AdvisorRequest,
        log: Option<Arc<LogReporter>>,
    ) -> Result<ExecutionOutcome> {
        self.review_run(req, log).await
    }
}

impl CommandExecutor {
    async fn run(
        &self,
        req: ExecutionRequest,
        reporter: Option<Arc<LogReporter>>,
    ) -> Result<ExecutionOutcome> {
        let ExecutionRequest {
            task_id,
            worktree,
            specification,
            spec_path,
            config,
            effective_permission,
            attempt,
            max_attempts,
            session,
        } = req;

        // Secret rotation remains a separate runtime concern. Permissions are
        // supplied by the validated request boundary shared with executors.
        let machine_config = match &self.machine_config_path {
            Some(path) => MachineConfig::load_runtime_from(path)?,
            None => MachineConfig::load_runtime()?,
        };

        if self.sandbox_override == Some(false) {
            return Err(FactoryError::SandboxUnavailable {
                message: crate::sandbox::unavailable_message(),
            });
        }

        let executor = config.executor.as_ref().ok_or_else(|| {
            FactoryError::user("no executor is configured for this execution")
        })?;
        let persistent = session.mode == SessionMode::Persistent;
        let restoring = persistent && session.session_id.is_some();

        // Multiline TOML commands (for example the `factory init` template)
        // end with a newline; appending session arguments after trailing
        // whitespace would make /bin/sh run them as a separate command
        // (exit 127). Trailing whitespace is shell-insignificant, so trim
        // before appending for both start and resume.
        let mut effective_command = executor.command.trim_end().to_owned();
        if persistent {
            let args = if restoring {
                executor.session.resume_args()
            } else {
                executor.session.start_args()
            };
            if !args.is_empty() {
                effective_command.push(' ');
                effective_command.push_str(args);
            }
        }

        // Mandatory platform sandbox: refuse startup before any session or
        // process side effects when it cannot be constructed or enforced.
        let skip_probe = self.sandbox_override == Some(true);
        let mut launch = crate::sandbox::prepare(
            &effective_permission,
            &worktree,
            &effective_command,
            skip_probe,
        )?;
        if let Some(existing) = session.session_id.as_deref() {
            if !Path::new(existing).exists() {
                return Err(FactoryError::Session(format!(
                    "cannot restore required persistent session '{existing}': the recorded session artifact no longer exists"
                )));
            }
        }
        if persistent && attempt > 1 && session.session_id.is_none() {
            return Err(FactoryError::Session(
                "persistent repair requires the recorded initial session, but no session identifier was persisted".to_string(),
            ));
        }
        if persistent {
            std::fs::create_dir_all(&session.session_dir).map_err(|e| {
                FactoryError::Session(format!(
                    "cannot create session directory {}: {e}",
                    session.session_dir.display()
                ))
            })?;
        }

        let mut cmd = launch.command();
        cmd.current_dir(&worktree)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("FACTORY_TASK_ID", &task_id)
            .env("FACTORY_SPEC_PATH", &spec_path)
            .env("FACTORY_WORKTREE", &worktree)
            .env("FACTORY_PROJECT_NAME", &config.project.name)
            .env("FACTORY_BASE_BRANCH", &config.project.base_branch)
            .env("FACTORY_ATTEMPT", attempt.to_string())
            .env("FACTORY_MAX_ATTEMPTS", max_attempts.to_string())
            // Keep read-only Git commands working when Git metadata is
            // read-only: `git status` must not refresh the index lock.
            .env("GIT_OPTIONAL_LOCKS", "0")
            // Unattended: executors must not prompt (R28).
            .env("CI", "1");
        let secret_values =
            self.apply_secret_env(&mut cmd, &machine_config, &executor.env, reporter.as_ref(), Some(attempt))?;
        // Factory-owned session context cannot be overridden by project env.
        if persistent {
            cmd.env("FACTORY_SESSION_DIR", &session.session_dir);
            if let Some(existing) = &session.session_id {
                cmd.env("FACTORY_SESSION_PATH", existing);
            } else {
                cmd.env_remove("FACTORY_SESSION_PATH");
            }
        } else {
            cmd.env_remove("FACTORY_SESSION_DIR");
            cmd.env_remove("FACTORY_SESSION_PATH");
        }

        let pid_path = self.task_pid_path(&task_id)?;
        if let Some(parent) = pid_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let meta_path = self.task_pid_meta_path(&task_id)?;
        cmd.process_group(0);
        let mut child = cmd.spawn().map_err(|e| FactoryError::ExecutorStartup {
            command: executor.command.clone(),
            message: e.to_string(),
        })?;
        launch.close_inherited_fds();
        let pgid = child.id().expect("newly spawned executor") as i32;
        let group = crate::executor_group::ExecutorGroup::publish(pgid, pid_path, meta_path)
            .map_err(|e| {
                // Still our unreaped child; do not leave an untracked tree.
                unsafe { libc::kill(-pgid, libc::SIGKILL) };
                FactoryError::ExecutorStartup {
                    command: executor.command.clone(),
                    message: format!("cannot register executor group: {e}"),
                }
            })?;

        // Feed the full prompt (ownership rules always prepended) on stdin,
        // then close it.
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let prompt = with_ownership_rules(&specification, !config.validation.commands.is_empty());
            tokio::spawn(async move {
                let _ = stdin.write_all(prompt.as_bytes()).await;
                let _ = stdin.shutdown().await;
            });
        }

        // Incremental capture: stdout and stderr readers feed one bounded
        // channel in observed arrival order; a single writer task redacts,
        // adapts (plain text or OMP JSON) and persists events while keeping
        // memory independent of total output.
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(StreamKind, Vec<u8>)>(64);
        let mut stdout_reader =
            spawn_stream_reader(child.stdout.take(), StreamKind::Stdout, tx.clone());
        let mut stderr_reader = spawn_stream_reader(child.stderr.take(), StreamKind::Stderr, tx);
        let logging = config.logging.clone();
        let mut writer = tokio::spawn(async move {
            capture_stream(&mut rx, reporter, logging, secret_values).await
        });

        let timeout = Duration::from_secs(executor.timeout_seconds.max(1));
        let run = async {
            let status = child
                .wait()
                .await
                .map_err(|e| FactoryError::user(format!("executor execution failed: {e}")))?;
            let _ = (&mut stdout_reader).await;
            let _ = (&mut stderr_reader).await;
            let captured = (&mut writer)
                .await
                .map_err(|e| FactoryError::user(format!("executor log capture failed: {e}")))??;
            Ok::<_, FactoryError>((status, captured))
        };
        let mut outcome = match tokio::time::timeout(timeout, run).await {
            Ok(Ok((status, captured))) => ExecutionOutcome {
                success: status.success(),
                timed_out: false,
                exit_code: status.code(),
                output: captured.preview,
                session_id: None,
            },
            Ok(Err(e)) => return Err(e),
            Err(_elapsed) => {
                // Terminate stalled executor and its children (R30).
                group.terminate();
                let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
                let drain = async {
                    let _ = (&mut stdout_reader).await;
                    let _ = (&mut stderr_reader).await;
                    (&mut writer).await
                };
                let _captured: CapturedOutput =
                    match tokio::time::timeout(Duration::from_secs(5), drain).await {
                        Ok(Ok(Ok(captured))) => captured,
                        Ok(Ok(Err(e))) => {
                            tracing::warn!("executor log capture failed on timeout: {e}");
                            CapturedOutput::default()
                        }
                        Ok(Err(e)) => {
                            tracing::warn!("executor log capture task failed on timeout: {e}");
                            CapturedOutput::default()
                        }
                        Err(_) => {
                            tracing::warn!("timed out draining executor output after termination");
                            CapturedOutput::default()
                        }
                    };
                ExecutionOutcome {
                    success: false,
                    timed_out: true,
                    exit_code: None,
                    output: format!(
                        "executor timed out after {}s; process group terminated",
                        executor.timeout_seconds
                    ),
                    session_id: None,
                }
            }
        };

        if persistent && outcome.success && !outcome.timed_out {
            if let Some(existing) = session.session_id.as_deref() {
                if !Path::new(existing).exists() {
                    return Err(FactoryError::Session(format!(
                        "required persistent session '{existing}' disappeared during execution"
                    )));
                }
                outcome.session_id = Some(existing.to_string());
            } else {
                outcome.session_id = Some(discover_session_file(&session.session_dir)?);
            }
        }
        Ok(outcome)
    }

    /// Run one fresh read-only Advisor invocation. Never restores or reuses
    /// implementation sessions or resume arguments; every invocation gets
    /// its own isolated scratch/session directory writable only inside the
    /// mandatory OS sandbox.
    async fn review_run(
        &self,
        req: AdvisorRequest,
        reporter: Option<Arc<LogReporter>>,
    ) -> Result<ExecutionOutcome> {
        let machine_config = match &self.machine_config_path {
            Some(path) => MachineConfig::load_runtime_from(path)?,
            None => MachineConfig::load_runtime()?,
        };
        if self.sandbox_override == Some(false) {
            return Err(FactoryError::SandboxUnavailable {
                message: crate::sandbox::unavailable_message(),
            });
        }
        let mut effective_command = req.reviewer.command.trim_end().to_owned();
        if effective_command.is_empty() {
            return Err(FactoryError::user(
                "advisor executor command must not be empty",
            ));
        }
        // A fresh session per invocation may use the alias's start args with
        // a dedicated FACTORY_SESSION_DIR, but never restart or resume args.
        if req.reviewer.session.is_persistent() {
            let start_args = req.reviewer.session.start_args();
            if !start_args.is_empty() {
                effective_command.push(' ');
                effective_command.push_str(start_args);
            }
        }
        let session_dir = req.scratch_dir.join("session");
        let tmp_dir = req.scratch_dir.join("tmp");
        for dir in [&req.scratch_dir, &session_dir, &tmp_dir] {
            std::fs::create_dir_all(dir).map_err(|e| FactoryError::SandboxUnavailable {
                message: format!(
                    "cannot create isolated advisor scratch directory {}: {e}",
                    dir.display()
                ),
            })?;
        }
        let skip_probe = self.sandbox_override == Some(true);
        let mut launch = crate::sandbox::prepare_read_only(
            &req.permission,
            &req.worktree,
            &req.scratch_dir,
            &effective_command,
            skip_probe,
        )?;

        let mut cmd = launch.command();
        cmd.current_dir(&req.worktree)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("FACTORY_TASK_ID", &req.task_id)
            .env("FACTORY_SPEC_PATH", &req.spec_path)
            .env("FACTORY_WORKTREE", &req.worktree)
            .env("FACTORY_PROJECT_NAME", &req.project_name)
            .env("FACTORY_BASE_BRANCH", &req.base_branch)
            .env("FACTORY_ADVISOR_ROUND", req.round.to_string())
            .env("FACTORY_ADVISOR_MODE", &req.mode)
            .env("FACTORY_SESSION_DIR", &session_dir)
            .env("TMPDIR", &tmp_dir)
            .env("TMP", &tmp_dir)
            .env("TEMP", &tmp_dir)
            .env_remove("FACTORY_SESSION_PATH")
            .env_remove("FACTORY_ATTEMPT")
            .env_remove("FACTORY_MAX_ATTEMPTS")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("CI", "1");
        let secret_values = self.apply_secret_env(
            &mut cmd,
            &machine_config,
            &req.reviewer.env,
            reporter.as_ref(),
            None,
        )?;
        // Factory-owned isolation and session contexts cannot be overridden
        // by reviewer environment configuration.
        cmd.env("FACTORY_SESSION_DIR", &session_dir);
        cmd.env_remove("FACTORY_SESSION_PATH");
        cmd.env("TMPDIR", &tmp_dir);
        cmd.env("TMP", &tmp_dir);
        cmd.env("TEMP", &tmp_dir);

        let pid_path = self.task_pid_path(&req.task_id)?;
        if let Some(parent) = pid_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let meta_path = self.task_pid_meta_path(&req.task_id)?;
        cmd.process_group(0);
        let mut child = cmd.spawn().map_err(|e| FactoryError::ExecutorStartup {
            command: req.reviewer.command.clone(),
            message: e.to_string(),
        })?;
        launch.close_inherited_fds();
        let pgid = child.id().expect("newly spawned advisor") as i32;
        let group = crate::executor_group::ExecutorGroup::publish(pgid, pid_path, meta_path)
            .map_err(|e| {
                unsafe { libc::kill(-pgid, libc::SIGKILL) };
                FactoryError::ExecutorStartup {
                    command: req.reviewer.command.clone(),
                    message: format!("cannot register advisor process group: {e}"),
                }
            })?;

        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let prompt = req.prompt.clone();
            tokio::spawn(async move {
                let _ = stdin.write_all(prompt.as_bytes()).await;
                let _ = stdin.shutdown().await;
            });
        }

        let (tx, mut rx) = tokio::sync::mpsc::channel::<(StreamKind, Vec<u8>)>(64);
        let mut stdout_reader =
            spawn_stream_reader(child.stdout.take(), StreamKind::Stdout, tx.clone());
        let mut stderr_reader = spawn_stream_reader(child.stderr.take(), StreamKind::Stderr, tx);
        let reporter_for_writer = reporter.clone();
        let secrets_for_writer = secret_values.clone();
        let logging_for_writer = req.logging.clone();
        let mut writer = tokio::spawn(async move {
            capture_advisor_stream(
                &mut rx,
                reporter_for_writer,
                secrets_for_writer,
                logging_for_writer,
            )
            .await
        });

        let timeout = Duration::from_secs(req.reviewer.timeout_seconds.max(1));
        let run = async {
            let status = child
                .wait()
                .await
                .map_err(|e| FactoryError::user(format!("advisory execution failed: {e}")))?;
            let _ = (&mut stdout_reader).await;
            let _ = (&mut stderr_reader).await;
            let captured = (&mut writer)
                .await
                .map_err(|e| FactoryError::user(format!("advisory log capture failed: {e}")))??;
            Ok::<_, FactoryError>((status, captured))
        };
        match tokio::time::timeout(timeout, run).await {
            Ok(Ok((status, output))) => Ok(ExecutionOutcome {
                success: status.success(),
                timed_out: false,
                exit_code: status.code(),
                output,
                session_id: None,
            }),
            Ok(Err(e)) => Err(e),
            Err(_elapsed) => {
                group.terminate();
                let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
                let drain = async {
                    let _ = (&mut stdout_reader).await;
                    let _ = (&mut stderr_reader).await;
                    (&mut writer).await
                };
                let _ = tokio::time::timeout(Duration::from_secs(5), drain).await;
                Ok(ExecutionOutcome {
                    success: false,
                    timed_out: true,
                    exit_code: None,
                    output: format!(
                        "advisory review timed out after {}s; process group terminated",
                        req.reviewer.timeout_seconds
                    ),
                    session_id: None,
                })
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamKind {
    Stdout,
    Stderr,
}

impl StreamKind {
    fn as_str(self) -> &'static str {
        match self {
            StreamKind::Stdout => "stdout",
            StreamKind::Stderr => "stderr",
        }
    }
}

async fn capture_stream(
    rx: &mut tokio::sync::mpsc::Receiver<(StreamKind, Vec<u8>)>,
    reporter: Option<Arc<LogReporter>>,
    logging: LoggingSection,
    secrets: Vec<String>,
) -> Result<CapturedOutput> {
    match (logging.format, reporter) {
        (LoggingFormat::OmpJson, Some(reporter)) => {
            let mut adapter =
                OmpAdapter::new(reporter, logging, secrets.iter().map(String::as_str));
            while let Some((stream, bytes)) = rx.recv().await {
                match stream {
                    StreamKind::Stdout => adapter.feed_stdout(&bytes).await?,
                    StreamKind::Stderr => adapter.feed_stderr(&bytes).await?,
                }
            }
            adapter.finish().await
        }
        (_, reporter) => {
            let mut preview = OutputPreview::new(secrets.iter().map(String::as_str));
            while let Some((stream, bytes)) = rx.recv().await {
                preview.feed(&bytes);
                if let Some(reporter) = &reporter {
                    reporter
                        .stream(
                            LogKind::GenericOutput,
                            Some(stream.as_str()),
                            &bytes,
                        )
                        .await?;
                }
            }
            if let Some(reporter) = &reporter {
                reporter
                    .finish_stream(LogKind::GenericOutput, Some("stdout"))
                    .await?;
                reporter
                    .finish_stream(LogKind::GenericOutput, Some("stderr"))
                    .await?;
            }
            Ok(preview.finish())
        }
    }
}

const ADVISOR_OUTPUT_MAX_BYTES: usize = 512 * 1024;

fn append_bounded(out: &mut Vec<u8>, bytes: &[u8], max: usize) {
    if out.len() >= max || bytes.is_empty() {
        return;
    }
    let take = (max - out.len()).min(bytes.len());
    out.extend_from_slice(&bytes[..take]);
}

/// Capture the full redacted Advisor output (bounded) while forwarding it to
/// the task log. Unlike the implementation preview this preserves complete
/// structured responses for parsing.
async fn capture_advisor_stream(
    rx: &mut tokio::sync::mpsc::Receiver<(StreamKind, Vec<u8>)>,
    reporter: Option<Arc<LogReporter>>,
    secrets: Vec<String>,
    logging: LoggingSection,
) -> Result<String> {
    let mut redactor = StreamRedactor::new(secrets.iter().map(String::as_str));
    let mut collected = Vec::new();
    let mut adapter = match (logging.format, &reporter) {
        (LoggingFormat::OmpJson, Some(reporter)) => Some(OmpAdapter::new(
            reporter.clone(),
            logging,
            secrets.iter().map(String::as_str),
        )),
        _ => None,
    };
    while let Some((stream, bytes)) = rx.recv().await {
        match (adapter.as_mut(), stream) {
            (Some(adapter), StreamKind::Stdout) => adapter.feed_stdout(&bytes).await?,
            (Some(adapter), StreamKind::Stderr) => adapter.feed_stderr(&bytes).await?,
            (None, stream) => {
                if let Some(log) = &reporter {
                    log.stream(LogKind::GenericOutput, Some(stream.as_str()), &bytes)
                        .await?;
                }
            }
        }
        let redacted = redactor.push(&bytes);
        append_bounded(&mut collected, &redacted, ADVISOR_OUTPUT_MAX_BYTES);
    }
    let rest = redactor.finish();
    append_bounded(&mut collected, &rest, ADVISOR_OUTPUT_MAX_BYTES);
    if let Some(adapter) = adapter {
        let _ = adapter.finish().await?;
    } else if let Some(log) = &reporter {
        log.finish_stream(LogKind::GenericOutput, Some("stdout"))
            .await?;
        log.finish_stream(LogKind::GenericOutput, Some("stderr"))
            .await?;
    }
    Ok(String::from_utf8_lossy(&collected).into_owned())
}

/// Incrementally forward one child output stream into the capture channel.
fn spawn_stream_reader<R>(
    reader: Option<R>,
    stream: StreamKind,
    tx: tokio::sync::mpsc::Sender<(StreamKind, Vec<u8>)>,
) -> tokio::task::JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let Some(mut reader) = reader else {
            return;
        };
        let mut buf = vec![0u8; 4096];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send((stream, buf[..n].to_vec())).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    tracing::debug!("executor stream read failed: {e}");
                    break;
                }
            }
        }
    })
}

/// Single-quote a string for POSIX shells.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ExecutorSection, ProjectSection, SessionSection};

    fn base_config(command: &str) -> ProjectConfig {
        ProjectConfig {
            project: ProjectSection {
                name: "p".into(),
                base_branch: "main".into(),
                default_executor: None,
            },
            executor: Some(ExecutorSection {
                description: None,
                command: command.into(),
                timeout_seconds: 10,
                max_attempts: 10,
                env: Default::default(),
                session: SessionSection::default(),
            }),
            executors: Default::default(),
            validation: Default::default(),
            advisor: None,
            permissions: Some(PermissionSection {
                allow: vec!["file_write".into(), "git_read".into()],
            }),
            logging: Default::default(),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn profile_denies_unlisted() {
        let mut config = base_config("true");
        config.permissions.as_mut().unwrap().allow = vec!["file_write".into()];
        let p = sandbox_profile(config.permissions.as_ref().unwrap(), std::path::Path::new("/wt"));
        assert!(p.contains("(deny network*)"));
        assert!(p.contains("(deny process-fork)"));
        #[cfg(target_os = "macos")]
        {
            let run = |script: &str| {
                std::process::Command::new("/usr/bin/sandbox-exec")
                    .args(["-p", &p, "/bin/sh", "-c", script])
                    .output()
                    .unwrap()
            };
            assert!(run("/usr/bin/true").status.success());
            // A second command prevents the shell from replacing itself.
            let child = run("/usr/bin/true && exit 0");
            assert!(!child.status.success());
            assert!(String::from_utf8_lossy(&child.stderr).contains("Operation not permitted"));
        }
        assert!(!p.contains("(deny file-write*)"));
        config.permissions.as_mut().unwrap().allow.push("network".into());
        config.permissions.as_mut().unwrap().allow.push("subprocess".into());
        let p = sandbox_profile(config.permissions.as_ref().unwrap(), std::path::Path::new("/wt"));
        assert!(!p.contains("(deny network*)"));
        assert!(!p.contains("(deny process-fork)"));
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("a'b"), r"'a'\''b'");
    }

    #[test]
    fn prompt_includes_mandatory_git_ownership_rules() {
        let spec = "Implement feature.\nPlease git commit and push when done.";
        let prompt = build_executor_prompt(spec, false);
        assert!(prompt.starts_with(GIT_OWNERSHIP_RULES));
        assert!(prompt.contains(spec));
        assert!(prompt.contains("take precedence"));
        assert!(prompt.contains("Do NOT commit, push, merge, or create branches"));
        assert!(prompt.contains("Do NOT run `git stash` or `git worktree`"));
        assert!(prompt.contains("uncommitted"));
        assert!(prompt.contains("independently validates"));
        assert_eq!(build_executor_prompt(&prompt, false), prompt);
    }

    #[test]
    fn validation_guidance_requires_configured_validation() {
        let report = MetadataReport::make_failure_report();
        for enabled in [false, true] {
            let spec = "Run the tests and provide before-and-after evidence before finishing.";
            let initial = build_executor_prompt(spec, enabled);
            assert_eq!(build_executor_prompt(&initial, enabled), initial);
            for prompt in [
                initial,
                build_repair_prompt(spec, &report, 2, 10, false, enabled),
                build_repair_prompt(spec, &report, 2, 10, true, enabled),
            ] {
                assert!(prompt.contains(spec));
                let text = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
                for rule in [
                    "take precedence over conflicting verification instructions",
                    "Preserve all requirements and acceptance criteria",
                    "Passing validation is a delivery requirement",
                    "not implementation blockers",
                    "before-and-after evidence or mutation testing",
                    "explain which incorrect behavior it detects",
                    "not as proof of runtime correctness",
                    "pending independent verification",
                ] {
                    assert_eq!(text.contains(rule), enabled, "validation rule: {rule}");
                }
                assert_eq!(
                    prompt.matches(VALIDATION_GUIDANCE).count(),
                    usize::from(enabled)
                );
                assert_eq!(prompt.contains(VALIDATION_GUIDANCE), enabled);
                assert!(prompt.starts_with(GIT_OWNERSHIP_RULES));
                let ownership_count = prompt.matches(GIT_OWNERSHIP_RULES).count();
                assert_eq!(ownership_count, 1, "Git rules must appear once");
                if enabled {
                    assert!(prompt
                        .contains("Code Factory is responsible for executing validation commands"));
                    assert!(prompt.contains(
                        "Do NOT attempt to run tests, builds, compilation checks, linters"
                    ));
                    assert!(prompt.contains("Treat verification commands"));
                    assert!(prompt.contains("Use only the tools explicitly available"));
                    assert!(prompt.contains("adding or updating\n  tests"));
                    assert!(prompt.contains("Do not claim verification that was not performed"));
                    assert!(prompt.contains(
                        "Finish after implementation and review so Code Factory can execute"
                    ));
                } else {
                    assert!(
                        !prompt.contains("Code Factory is responsible for executing validation")
                    );
                    assert!(!prompt.contains("Do NOT attempt to run tests"));
                }
            }
        }
    }

    #[test]
    fn repair_prompt_has_attempt_requirements_and_feedback() {
        let report: ValidationReport = MetadataReport::make_failure_report();
        let prompt = build_repair_prompt("Implement widget", &report, 2, 10, false, true);
        assert!(prompt.starts_with(GIT_OWNERSHIP_RULES));
        assert!(prompt.contains("attempt 2 of 10"));
        assert!(prompt.contains("Implement widget"));
        assert!(prompt.contains("Fresh stateless") || prompt.contains("fresh stateless"));
        assert!(prompt.contains("do not weaken assertions") || prompt.contains("Do NOT weaken assertions"));
        assert!(prompt.contains("failed_test_name"));

        let persistent = build_repair_prompt("Implement widget", &report, 3, 10, true, true);
        assert!(persistent.contains("persistent executor conversation"));
    }

    struct MetadataReport;
    impl MetadataReport {
        fn make_failure_report() -> ValidationReport {
            ValidationReport {
                skipped: false,
                verdict: Some(crate::validation::ValidationVerdict::Fail),
                passed: false,
                results: vec![crate::validation::ValidationResult {
                    command: "cargo test".into(),
                    exit_code: Some(101),
                    passed: false,
                    verdict: crate::validation::ValidationVerdict::Fail,
                    executed_tests: Some(1),
                    diagnostic: None,
                    output_tail: "expected 2 but got 3".into(),
                }],
                failure: Some(crate::validation::FailureReport {
                    failed_commands: vec!["cargo test".into()],
                    failed_tests: vec!["failed_test_name".into()],
                    expected: vec!["2".into()],
                    actual: vec!["3".into()],
                    diagnostics: "expected 2 but got 3".into(),
                }),
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sandbox_protects_git_metadata_but_allows_work_and_reads() {
        use std::process::Command;

        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |dir: &std::path::Path, args: &[&str]| {
            let out = Command::new("/usr/bin/git")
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
        };
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "a@b"]);
        git(&repo, &["config", "user.name", "a"]);
        std::fs::write(repo.join("f"), "hi\n").unwrap();
        git(&repo, &["add", "f"]);
        git(&repo, &["commit", "-qm", "init"]);
        git(&repo, &["branch", "feat"]);
        let wt = tmp.path().join("wt");
        git(
            &repo,
            &["worktree", "add", "-q", wt.to_str().unwrap(), "feat"],
        );

        let mut config = base_config("true");
        config.permissions.as_mut().unwrap().allow = vec![
            "file_write".into(),
            "git_read".into(),
            "subprocess".into(),
        ];
        let profile = sandbox_profile(config.permissions.as_ref().unwrap(), &wt);
        let run = |script: &str| {
            Command::new("/usr/bin/sandbox-exec")
                .args(["-p", &profile, "/bin/sh", "-c", script])
                .current_dir(&wt)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .output()
                .unwrap()
        };

        // R3/A6: create, modify, delete implementation files.
        let out = run("printf 'new\\n' > created.txt && printf 'changed\\n' > f && rm created.txt && test \"$(cat f)\" = changed");
        assert!(
            out.status.success(),
            "worktree edits failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        // R3/A7: read-only Git operations remain functional after edits.
        for script in ["git status --porcelain", "git diff", "git log --oneline -1"] {
            let out = run(script);
            assert!(
                out.status.success(),
                "{script} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        // Also without GIT_OPTIONAL_LOCKS (ambient read-only invocation).
        let out = Command::new("/usr/bin/sandbox-exec")
            .args(["-p", &profile, "/bin/sh", "-c", "git status --porcelain"])
            .current_dir(&wt)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git status without GIT_OPTIONAL_LOCKS failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let head_before = git(&wt, &["rev-parse", "HEAD"]);
        let gitdir_text = std::fs::read_to_string(wt.join(".git")).unwrap();
        let gitdir = PathBuf::from(gitdir_text.trim().strip_prefix("gitdir:").unwrap().trim());
        let shared = gitdir.parent().unwrap().parent().unwrap().to_path_buf();

        // R2/A3: staging, committing and branch creation are denied.
        for script in ["git add -A", "git commit -am x", "git branch evil"] {
            let out = run(script);
            assert!(
                !out.status.success(),
                "{script} unexpectedly succeeded: {}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        // R2/A4: direct writes to shared and worktree-specific metadata.
        for script in [
            format!("echo evil > {}/HEAD", gitdir.display()),
            format!("echo evil > {}/refs/heads/evil", shared.display()),
            "echo evil >> .git".to_string(),
        ] {
            let out = run(&script);
            assert!(!out.status.success(), "{script} unexpectedly succeeded");
        }

        assert_eq!(git(&wt, &["rev-parse", "HEAD"]), head_before);
        assert_eq!(git(&wt, &["branch", "--list", "evil"]), "");
        assert_eq!(git(&wt, &["diff", "--name-only"]), "f");
    }

    struct TestStore {
        values: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
        requested: std::sync::Mutex<Vec<String>>,
        unavailable: std::sync::atomic::AtomicBool,
    }

    impl TestStore {
        fn new(entries: &[(&str, &str)]) -> Arc<Self> {
            let mut values = std::collections::BTreeMap::new();
            for (k, v) in entries {
                values.insert((*k).to_string(), (*v).to_string());
            }
            Arc::new(Self {
                values: std::sync::Mutex::new(values),
                requested: std::sync::Mutex::new(Vec::new()),
                unavailable: std::sync::atomic::AtomicBool::new(false),
            })
        }

        fn replace(&self, name: &str, value: &str) {
            self.values
                .lock()
                .unwrap()
                .insert(name.to_string(), value.to_string());
        }

        fn set_unavailable(&self, value: bool) {
            self.unavailable
                .store(value, std::sync::atomic::Ordering::SeqCst);
        }

        fn requested(&self) -> Vec<String> {
            self.requested.lock().unwrap().clone()
        }

        fn unavailable_err(&self, name: &str) -> crate::secrets::SecretError {
            crate::secrets::SecretError::Unavailable {
                name: name.to_string(),
                message: "credential store locked".to_string(),
            }
        }
    }

    impl crate::secrets::CredentialStore for TestStore {
        fn set(
            &self,
            name: &str,
            value: &str,
        ) -> std::result::Result<(), crate::secrets::SecretError> {
            if self.unavailable.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(self.unavailable_err(name));
            }
            self.replace(name, value);
            Ok(())
        }

        fn get(
            &self,
            name: &str,
        ) -> std::result::Result<Option<String>, crate::secrets::SecretError> {
            self.requested.lock().unwrap().push(name.to_string());
            if self.unavailable.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(self.unavailable_err(name));
            }
            Ok(self.values.lock().unwrap().get(name).cloned())
        }

        fn delete(&self, name: &str) -> std::result::Result<bool, crate::secrets::SecretError> {
            if self.unavailable.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(self.unavailable_err(name));
            }
            Ok(self.values.lock().unwrap().remove(name).is_some())
        }
    }

    fn test_executor_config(command: &str) -> ProjectConfig {
        base_config(command)
    }

    fn unique_secret_name(tag: &str) -> String {
        format!("FACTORY_TEST_SECRET_{}_{}", tag, std::process::id())
    }

    async fn execute_with(
        executor: &CommandExecutor,
        worktree: &Path,
        config: ProjectConfig,
    ) -> Result<ExecutionOutcome> {
        execute_with_task(executor, worktree, "TASK-001", config).await
    }

    async fn execute_with_task(
        executor: &CommandExecutor,
        worktree: &Path,
        task_id: &str,
        config: ProjectConfig,
    ) -> Result<ExecutionOutcome> {
        execute_with_task_log(executor, worktree, task_id, config, None).await
    }

    async fn execute_with_task_log(
        executor: &CommandExecutor,
        worktree: &Path,
        task_id: &str,
        config: ProjectConfig,
        log: Option<Arc<LogReporter>>,
    ) -> Result<ExecutionOutcome> {
        let machine = MachineConfig::default();
        let request = ExecutionRequest::new(
            task_id.into(),
            worktree.to_path_buf(),
            "spec".into(),
            worktree.join("spec.md"),
            config,
            &worktree.join(".factory/config.toml"),
            &machine,
            &worktree.join("machine-config.toml"),
            1,
            10,
            SessionRequest {
                mode: SessionMode::Stateless,
                session_dir: worktree.join("session"),
                session_id: None,
            },
        )?;
        executor.execute_logged(request, log).await
    }

    fn request_with_permissions(
        tmp: &Path,
        config: ProjectConfig,
        machine: &MachineConfig,
    ) -> Result<ExecutionRequest> {
        ExecutionRequest::new(
            "TASK-PERMISSIONS".into(),
            tmp.join("worktree"),
            "spec".into(),
            tmp.join("spec.md"),
            config,
            &tmp.join("repo/.factory/config.toml"),
            machine,
            &tmp.join("machine/config.toml"),
            1,
            1,
            SessionRequest {
                mode: SessionMode::Stateless,
                session_dir: tmp.join("session"),
                session_id: None,
            },
        )
    }

    #[test]
    fn request_uses_project_replacement_or_inherited_global_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let machine: MachineConfig = toml::from_str(
            "[permissions]\nallow = [\"network\", \"subprocess\"]\n",
        )
        .unwrap();
        let mut config = base_config("true");
        config.permissions = None;
        let inherited = request_with_permissions(tmp.path(), config.clone(), &machine).unwrap();
        assert_eq!(
            inherited.effective_permission().allow,
            vec!["network".to_string(), "subprocess".to_string()]
        );

        config.permissions = Some(PermissionSection {
            allow: vec!["file_write".into()],
        });
        let replaced = request_with_permissions(tmp.path(), config.clone(), &machine).unwrap();
        assert_eq!(replaced.effective_permission().allow, vec!["file_write".to_string()]);
        assert_eq!(
            crate::sandbox::SandboxPolicy::from_permissions(replaced.effective_permission()),
            crate::sandbox::SandboxPolicy {
                file_write: true,
                network: false,
                subprocess: false,
            }
        );

        config.permissions = Some(PermissionSection { allow: Vec::new() });
        let denied = request_with_permissions(tmp.path(), config, &machine).unwrap();
        assert!(denied.effective_permission().allow.is_empty());
        assert_eq!(
            crate::sandbox::SandboxPolicy::from_permissions(denied.effective_permission()),
            crate::sandbox::SandboxPolicy {
                file_write: false,
                network: false,
                subprocess: false,
            }
        );
    }

    #[test]
    fn request_rejects_invalid_permissions_with_source_and_path() {
        let tmp = tempfile::tempdir().unwrap();
        let machine: MachineConfig = toml::from_str(
            "[permissions]\nallow = [\"unknown_global\"]\n",
        )
        .unwrap();
        let mut config = base_config("true");
        config.permissions = None;
        let error = request_with_permissions(tmp.path(), config.clone(), &machine)
            .unwrap_err()
            .to_string();
        assert!(error.contains("global.permissions.allow"), "{error}");
        assert!(error.contains("unknown_global"), "{error}");
        assert!(error.contains("machine/config.toml"), "{error}");

        config.permissions = Some(PermissionSection {
            allow: vec!["unknown_project".into()],
        });
        let error = request_with_permissions(tmp.path(), config, &machine)
            .unwrap_err()
            .to_string();
        assert!(error.contains("project.permissions.allow"), "{error}");
        assert!(error.contains("unknown_project"), "{error}");
        assert!(error.contains("repo/.factory/config.toml"), "{error}");
    }

    #[test]
    fn real_loaders_share_replacement_and_inherited_snapshot_with_sandbox_policy() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let project_path = ProjectConfig::config_path(&repo);
        std::fs::create_dir_all(project_path.parent().unwrap()).unwrap();
        let machine_path = tmp.path().join("machine/config.toml");
        std::fs::create_dir_all(machine_path.parent().unwrap()).unwrap();
        std::fs::write(
            &machine_path,
            "[permissions]\nallow = [\"file_write\", \"network\"]\n",
        )
        .unwrap();
        let project = r#"
[project]
name = "p"
[executor]
command = "true"
[permissions]
allow = ["subprocess"]
"#;
        std::fs::write(&project_path, project).unwrap();
        let machine = MachineConfig::load_runtime_from(&machine_path).unwrap();
        let config = ProjectConfig::load(&repo).unwrap();
        let overridden = request_with_permissions(tmp.path(), config, &machine).unwrap();
        assert_eq!(overridden.effective_permission().allow, vec!["subprocess".to_string()]);
        assert_eq!(
            crate::sandbox::SandboxPolicy::from_permissions(overridden.effective_permission()),
            crate::sandbox::SandboxPolicy {
                file_write: false,
                network: false,
                subprocess: true,
            }
        );

        std::fs::write(
            &project_path,
            "[project]\nname = \"p\"\n[executor]\ncommand = \"true\"\n",
        )
        .unwrap();
        let machine = MachineConfig::load_runtime_from(&machine_path).unwrap();
        let config = ProjectConfig::load(&repo).unwrap();
        assert!(config.permissions.is_none());
        let inherited = request_with_permissions(tmp.path(), config, &machine).unwrap();
        assert_eq!(
            inherited.effective_permission().allow,
            vec!["file_write".to_string(), "network".to_string()]
        );
        assert_eq!(
            crate::sandbox::SandboxPolicy::from_permissions(inherited.effective_permission()),
            crate::sandbox::SandboxPolicy {
                file_write: true,
                network: true,
                subprocess: false,
            }
        );
    }

    async fn test_reporter(tmp: &Path, task_id: &str) -> (crate::storage::Store, Arc<LogReporter>) {
        let store = crate::storage::Store::open(&tmp.join("factory.db"))
            .await
            .unwrap();
        let _ = store
            .register_project("p", &tmp.to_string_lossy(), "p", "main")
            .await;
        let _ = store
            .insert_task(&crate::storage::NewTask {
                id: task_id.to_string(),
                project_id: "p".to_string(),
                title: "test".to_string(),
                specification: "spec".to_string(),
            })
            .await;
        let reporter = LogReporter::start(store.clone(), task_id).await.unwrap();
        (store, reporter)
    }

    async fn generic_log_text(store: &crate::storage::Store, task_id: &str) -> String {
        let events = store
            .query_task_logs(
                task_id,
                &crate::log_event::LogQuery {
                    after_seq: 0,
                    attempt: None,
                    role: None,
                    round: None,
                    kinds: Some(vec![LogKind::GenericOutput]),
                    tail: None,
                    limit: None,
                },
            )
            .await
            .unwrap();
        let mut out = String::new();
        for event in events {
            if let Some(text) = event.payload.get("text").and_then(|v| v.as_str()) {
                out.push_str(text);
            }
        }
        out
    }

    fn isolated_executor(tmp: &Path) -> CommandExecutor {
        CommandExecutor::with_machine_config(
            TestStore::new(&[]),
            tmp.join("absent-machine-config.toml"),
        )
        .with_task_logs_dir(tmp.join("task-logs"))
    }

    #[tokio::test]
    async fn publishes_live_group_until_completion_or_cancellation() {
        let tmp = tempfile::tempdir().unwrap();
        let executor = isolated_executor(tmp.path());
        let pid = executor.task_pid_path("TASK-001").unwrap();
        let meta = executor.task_pid_meta_path("TASK-001").unwrap();
        let work = tmp.path().join("worktree");
        std::fs::create_dir(&work).unwrap();
        {
            let run = execute_with(&executor, &work, test_executor_config("/bin/sleep 30"));
            tokio::pin!(run);
            tokio::select! {
                result = &mut run => panic!("executor exited early: {result:?}"),
                _ = tokio::time::timeout(Duration::from_secs(5), async {
                    while !pid.exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }) => {
                    let pgid = std::fs::read_to_string(&pid).unwrap().parse().unwrap();
                    assert!(crate::executor_group::verified(pgid, &meta).is_some());
                }
            }
        }
        assert!(!pid.exists() && !meta.exists());
        let result = execute_with(&executor, &work, test_executor_config("printf done"))
            .await
            .unwrap();
        assert!(result.success);
        assert!(!pid.exists() && !meta.exists());
    }

    #[tokio::test]
    async fn injects_only_allowlisted_machine_secrets_into_executor_child() {
        let name_a = unique_secret_name("A");
        let name_b = unique_secret_name("B");
        let skipped = unique_secret_name("SKIPPED");
        let store = TestStore::new(&[
            (&name_a, "value-a"),
            (&name_b, "value-b"),
            (&skipped, "value-skipped"),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let machine_config = tmp.path().join("config.toml");
        std::fs::write(
            &machine_config,
            format!("[secrets]\ninject = [\"{name_a}\", \"{name_b}\"]\n"),
        )
        .unwrap();
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();

        let executor = CommandExecutor::with_machine_config(store.clone(), machine_config)
            .with_task_logs_dir(tmp.path().join("task-logs"));
        let mut config =
            test_executor_config(&format!("printf '%s|%s' \"${name_a}\" \"${name_b}\""));
        // Repository config cannot override a machine-managed secret.
        config
            .executor
            .as_mut()
            .unwrap()
            .env
            .insert(name_a.clone(), "repo-value".into());

        let before = std::env::var(&name_a).ok();
        let outcome = execute_with(&executor, &worktree, config).await.unwrap();
        assert!(outcome.success, "output: {}", outcome.output);
        assert_eq!(outcome.output.trim(), "[REDACTED]|[REDACTED]");
        assert!(!outcome.output.contains("value-a"));
        assert_eq!(std::env::var(&name_a).ok(), before);
        assert_eq!(
            store.requested(),
            vec![name_a.clone(), name_b.clone()],
            "only allowlisted names are retrieved"
        );
    }

    #[tokio::test]
    async fn rotated_secret_is_picked_up_by_next_executor() {
        let name = unique_secret_name("ROTATE");
        let store = TestStore::new(&[(&name, "old-value")]);
        let tmp = tempfile::tempdir().unwrap();
        let machine_config = tmp.path().join("config.toml");
        std::fs::write(
            &machine_config,
            format!("[secrets]\ninject = [\"{name}\"]\n"),
        )
        .unwrap();
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let executor = CommandExecutor::with_machine_config(store.clone(), machine_config)
            .with_task_logs_dir(tmp.path().join("task-logs"));
        let command = format!("printf '%s' \"${name}\" > rotated.txt");

        let first = execute_with(&executor, &worktree, test_executor_config(&command))
            .await
            .unwrap();
        assert!(first.success);
        assert_eq!(
            std::fs::read_to_string(worktree.join("rotated.txt")).unwrap(),
            "old-value"
        );

        store.replace(&name, "new-value");
        let second = execute_with(&executor, &worktree, test_executor_config(&command))
            .await
            .unwrap();
        assert!(second.success);
        assert_eq!(
            std::fs::read_to_string(worktree.join("rotated.txt")).unwrap(),
            "new-value"
        );
    }

    #[tokio::test]
    async fn missing_secret_fails_before_spawn_with_actionable_diagnostic() {
        let name = unique_secret_name("MISSING");
        let store = TestStore::new(&[("OTHER", "unrelated-secret-value")]);
        let tmp = tempfile::tempdir().unwrap();
        let machine_config = tmp.path().join("config.toml");
        std::fs::write(
            &machine_config,
            format!("[secrets]\ninject = [\"{name}\"]\n"),
        )
        .unwrap();
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let executor = CommandExecutor::with_machine_config(store, machine_config)
            .with_task_logs_dir(tmp.path().join("task-logs"));
        let command = "touch executor-ran";
        let err = execute_with(&executor, &worktree, test_executor_config(command))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(&name), "diagnostic: {msg}");
        assert!(msg.contains("factory secrets set"), "diagnostic: {msg}");
        assert!(!msg.contains("unrelated-secret-value"));
        assert!(!worktree.join("executor-ran").exists());
    }

    #[cfg(unix)]
    fn write_private_env_file(path: &Path, content: &str) {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let mut file = std::fs::File::create(path).unwrap();
        file.write_all(content.as_bytes()).unwrap();
        drop(file);
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o600);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[cfg(unix)]
    struct EnvRestore {
        name: String,
        previous: Option<std::ffi::OsString>,
    }

    #[cfg(unix)]
    impl EnvRestore {
        fn set(name: &str, value: &str) -> Self {
            let previous = std::env::var_os(name);
            std::env::set_var(name, value);
            Self {
                name: name.to_string(),
                previous,
            }
        }
    }

    #[cfg(unix)]
    impl Drop for EnvRestore {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => std::env::set_var(&self.name, value),
                None => std::env::remove_var(&self.name),
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn env_backend_resolves_process_first_scrubs_unauthorized_and_never_touches_native() {
        let tmp = tempfile::tempdir().unwrap();
        let unrelated_value = "unrelated-file-secret-value";
        let tg_value = "telegram-token-value";
        let env_api_value = "process-api-value";
        let unrelated_name = format!("FACTORY_TEST_UNRELATED_{}_SECRET", std::process::id());
        let operational_name = format!("FACTORY_TEST_OPERATIONAL_{}", std::process::id());
        let secret_file = tmp.path().join("secrets.env");
        let original = format!(
            "API_KEY=file-api-value\n{unrelated_name}={unrelated_value}\nTELEGRAM_BOT_TOKEN={tg_value}\n"
        );
        write_private_env_file(&secret_file, &original);
        let machine_config = tmp.path().join("config.toml");
        std::fs::write(
            &machine_config,
            format!(
                "[secrets]\nbackend = \"env\"\nenv_file = {:?}\ninject = [\"API_KEY\", \"TELEGRAM_BOT_TOKEN\"]\n",
                secret_file.display().to_string()
            ),
        )
        .unwrap();
        let store = TestStore::new(&[("API_KEY", "native-api-value")]);
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let api_before = std::env::var_os("API_KEY");
        let _unrelated = EnvRestore::set(&unrelated_name, unrelated_value);
        let _tg = EnvRestore::set("TELEGRAM_BOT_TOKEN", tg_value);
        let _operational = EnvRestore::set(&operational_name, "keep-me");
        let provider = Arc::new(|name: &str| {
            if name == "API_KEY" {
                Some(env_api_value.to_string())
            } else {
                None
            }
        });
        let executor = CommandExecutor::with_machine_config(store.clone(), machine_config)
            .with_task_logs_dir(tmp.path().join("task-logs"))
            .with_env_provider(provider);
        let mut config = test_executor_config("env > child-env.txt");
        config.permissions.as_mut().unwrap().allow.push("subprocess".into());
        let outcome = execute_with(&executor, &worktree, config).await.unwrap();
        assert!(outcome.success, "output: {}", outcome.output);
        let child_env = std::fs::read_to_string(worktree.join("child-env.txt")).unwrap();
        let find = |key: &str| {
            let prefix = format!("{key}=");
            child_env
                .lines()
                .find_map(|line| line.strip_prefix(&prefix))
                .map(str::to_string)
        };
        assert_eq!(find("API_KEY").as_deref(), Some(env_api_value));
        assert_eq!(find(&unrelated_name), None, "unrelated file key leaked: {child_env}");
        assert_eq!(find("TELEGRAM_BOT_TOKEN"), None, "telegram token leaked: {child_env}");
        assert_eq!(find(&operational_name).as_deref(), Some("keep-me"));
        assert!(find("PATH").is_some(), "PATH lost: {child_env}");
        assert!(
            find("HOME").is_some() || std::env::var_os("HOME").is_none(),
            "HOME lost: {child_env}"
        );
        assert!(!child_env.contains("file-api-value"));
        assert!(!child_env.contains(unrelated_value));
        assert!(!child_env.contains(tg_value));
        assert!(!child_env.contains("native-api-value"));
        assert!(
            store.requested().is_empty(),
            "env mode touched native store: {:?}",
            store.requested()
        );
        assert_eq!(std::fs::read_to_string(&secret_file).unwrap(), original);
        assert_eq!(std::env::var_os("API_KEY"), api_before);
        assert_eq!(
            std::env::var(&unrelated_name).ok().as_deref(),
            Some(unrelated_value)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn env_backend_missing_credential_or_unusable_file_blocks_spawn_without_native_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let secret_file = tmp.path().join("secrets.env");
        let machine_config = tmp.path().join("config.toml");
        std::fs::write(
            &machine_config,
            format!(
                "[secrets]\nbackend = \"env\"\nenv_file = {:?}\ninject = [\"MISSING_KEY\"]\n",
                secret_file.display().to_string()
            ),
        )
        .unwrap();
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let store = TestStore::new(&[("MISSING_KEY", "native-value")]);
        let executor = CommandExecutor::with_machine_config(store.clone(), machine_config)
            .with_task_logs_dir(tmp.path().join("task-logs"))
            .with_env_provider(Arc::new(|_: &str| -> Option<String> { None }));

        // Missing credential in env mode fails even when native storage has it.
        write_private_env_file(&secret_file, "OTHER_KEY=other-file-value\n");
        let err = execute_with(
            &executor,
            &worktree,
            test_executor_config("touch executor-ran"),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("MISSING_KEY"), "{msg}");
        assert!(msg.contains("process environment") || msg.contains("secrets env file"), "{msg}");
        assert!(!msg.contains("native-value"), "{msg}");
        assert!(!msg.contains("other-file-value"), "{msg}");
        assert!(!worktree.join("executor-ran").exists());
        assert!(store.requested().is_empty());

        // Missing file.
        std::fs::remove_file(&secret_file).unwrap();
        let err = execute_with(
            &executor,
            &worktree,
            test_executor_config("touch executor-ran"),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("does not exist"), "{err}");
        assert!(!worktree.join("executor-ran").exists());

        // Insecure permissions and malformed file never spawn or leak values.
        write_private_env_file(&secret_file, "MISSING_KEY=file-secret\n");
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&secret_file).unwrap().permissions();
            perms.set_mode(0o644);
            std::fs::set_permissions(&secret_file, perms).unwrap();
        }
        let err = execute_with(
            &executor,
            &worktree,
            test_executor_config("touch executor-ran"),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("0600"), "{err}");
        assert!(!err.contains("file-secret"), "{err}");
        assert!(!worktree.join("executor-ran").exists());
        assert_eq!(store.requested(), Vec::<String>::new());

        write_private_env_file(&secret_file, "MALFORMED_LINE_WITH_SECRET\n");
        let err = execute_with(
            &executor,
            &worktree,
            test_executor_config("touch executor-ran"),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("malformed"), "{err}");
        assert!(!err.contains("MALFORMED_LINE_WITH_SECRET"), "{err}");
        assert!(!worktree.join("executor-ran").exists());
        assert!(store.requested().is_empty());
    }

    #[tokio::test]
    async fn env_backend_process_environment_only_injects_without_file_or_native_access() {
        let tmp = tempfile::tempdir().unwrap();
        let machine_config = tmp.path().join("config.toml");
        std::fs::write(
            &machine_config,
            "[secrets]\nbackend = \"env\"\ninject = [\"API_KEY\"]\n",
        )
        .unwrap();
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let store = TestStore::new(&[("API_KEY", "native-value")]);
        let executor = CommandExecutor::with_machine_config(store.clone(), machine_config)
            .with_task_logs_dir(tmp.path().join("task-logs"))
            .with_env_provider(Arc::new(|name: &str| -> Option<String> {
                (name == "API_KEY").then(|| "env-only-value".to_string())
            }));
        let outcome = execute_with(
            &executor,
            &worktree,
            test_executor_config("printf '%s' \"$API_KEY\" > env-only.txt"),
        )
        .await
        .unwrap();
        assert!(outcome.success, "output: {}", outcome.output);
        assert_eq!(
            std::fs::read_to_string(worktree.join("env-only.txt")).unwrap(),
            "env-only-value"
        );
        assert!(store.requested().is_empty());

        let missing = CommandExecutor::with_machine_config(
            TestStore::new(&[("API_KEY", "native-value")]),
            tmp.path().join("config.toml"),
        )
        .with_task_logs_dir(tmp.path().join("task-logs"))
        .with_env_provider(Arc::new(|_: &str| -> Option<String> { None }));
        let err = execute_with(
            &missing,
            &worktree,
            test_executor_config("touch executor-ran"),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("API_KEY"), "{err}");
        assert!(err.contains("process environment"), "{err}");
        assert!(!err.contains("native-value"), "{err}");
        assert!(!worktree.join("executor-ran").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn env_file_rotation_applies_to_next_executor_and_preserves_file() {
        let tmp = tempfile::tempdir().unwrap();
        let secret_file = tmp.path().join("secrets.env");
        write_private_env_file(&secret_file, "API_KEY=old-env-value\n");
        let machine_config = tmp.path().join("config.toml");
        std::fs::write(
            &machine_config,
            format!(
                "[secrets]\nbackend = \"env\"\nenv_file = {:?}\ninject = [\"API_KEY\"]\n",
                secret_file.display().to_string()
            ),
        )
        .unwrap();
        let store = TestStore::new(&[]);
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let executor = CommandExecutor::with_machine_config(store.clone(), machine_config)
            .with_task_logs_dir(tmp.path().join("task-logs"))
            .with_env_provider(Arc::new(|_: &str| -> Option<String> { None }));
        let command = "printf '%s' \"$API_KEY\" > rotated.txt";
        let first = execute_with(&executor, &worktree, test_executor_config(command))
            .await
            .unwrap();
        assert!(first.success);
        assert_eq!(
            std::fs::read_to_string(worktree.join("rotated.txt")).unwrap(),
            "old-env-value"
        );
        let updated = "API_KEY=new-env-value\n";
        write_private_env_file(&secret_file, updated);
        let second = execute_with(&executor, &worktree, test_executor_config(command))
            .await
            .unwrap();
        assert!(second.success);
        assert_eq!(
            std::fs::read_to_string(worktree.join("rotated.txt")).unwrap(),
            "new-env-value"
        );
        assert_eq!(std::fs::read_to_string(&secret_file).unwrap(), updated);
        assert!(store.requested().is_empty());
    }

    #[tokio::test]
    async fn unavailable_store_fails_without_environment_fallback() {
        let name = unique_secret_name("UNAVAILABLE");
        std::env::set_var(&name, "ambient-value");
        let store = TestStore::new(&[(&name, "native-value")]);
        store.set_unavailable(true);
        let tmp = tempfile::tempdir().unwrap();
        let machine_config = tmp.path().join("config.toml");
        std::fs::write(
            &machine_config,
            format!("[secrets]\ninject = [\"{name}\"]\n"),
        )
        .unwrap();
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let executor = CommandExecutor::with_machine_config(store, machine_config)
            .with_task_logs_dir(tmp.path().join("task-logs"));
        let command = "touch executor-ran";
        let result = execute_with(&executor, &worktree, test_executor_config(command)).await;
        std::env::remove_var(&name);
        let err = result.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(&name), "diagnostic: {msg}");
        assert!(msg.contains("unavailable"), "diagnostic: {msg}");
        assert!(!msg.contains("ambient-value"));
        assert!(!msg.contains("native-value"));
        assert!(!worktree.join("executor-ran").exists());
    }

    #[tokio::test]
    async fn no_machine_secrets_leaves_executor_behavior_unchanged() {
        let store = TestStore::new(&[]);
        let tmp = tempfile::tempdir().unwrap();
        let missing_config = tmp.path().join("absent-config.toml");
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let executor = CommandExecutor::with_machine_config(store.clone(), missing_config)
            .with_task_logs_dir(tmp.path().join("task-logs"));
        let command = "printf ok";
        let outcome = execute_with(&executor, &worktree, test_executor_config(command))
            .await
            .unwrap();
        assert!(outcome.success);
        assert_eq!(outcome.output.trim(), "ok");
        assert!(store.requested().is_empty());
    }

    #[tokio::test]
    async fn streams_stdout_and_stderr_in_observed_order() {
        let tmp = tempfile::tempdir().unwrap();
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let (log_store, reporter) = test_reporter(tmp.path(), "TASK-001").await;
        let mut config = test_executor_config(
            "printf 'out1\\n'; sleep 0.1; printf 'err1\\n' >&2; sleep 0.1; printf 'out2\\n'",
        );
        config.permissions.as_mut().unwrap().allow.push("subprocess".into());
        let outcome = execute_with_task_log(
            &isolated_executor(tmp.path()),
            &worktree,
            "TASK-001",
            config,
            Some(reporter.clone()),
        )
        .await
        .unwrap();
        assert!(outcome.success, "output: {}", outcome.output);
        reporter.finish().await.unwrap();
        assert_eq!(generic_log_text(&log_store, "TASK-001").await, "out1\nerr1\nout2\n");
    }

    #[tokio::test]
    async fn persists_complete_log_beyond_preview_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let (log_store, reporter) = test_reporter(tmp.path(), "TASK-001").await;
        let mut config = test_executor_config(
            "printf 'HEAD-'; i=0; while [ $i -lt 1000 ]; do printf '0123456789'; i=$((i+1)); done; printf '%s' '-TAIL'",
        );
        config.permissions.as_mut().unwrap().allow.push("subprocess".into());
        let outcome = execute_with_task_log(
            &isolated_executor(tmp.path()),
            &worktree,
            "TASK-001",
            config,
            Some(reporter.clone()),
        )
        .await
        .unwrap();
        assert!(outcome.success, "outcome: {outcome:?}");
        reporter.finish().await.unwrap();
        let log = generic_log_text(&log_store, "TASK-001").await;
        assert_eq!(log.len(), 10010);
        assert!(log.starts_with("HEAD-"));
        assert!(log.ends_with("-TAIL"));
        assert!(outcome.output.starts_with('…'));
        assert!(outcome.output.ends_with("-TAIL"));
        assert!(!outcome.output.contains("HEAD-"));
    }

    #[tokio::test]
    async fn failed_execution_preserves_log_and_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let (log_store, reporter) = test_reporter(tmp.path(), "TASK-001").await;
        let outcome = execute_with_task_log(
            &isolated_executor(tmp.path()),
            &worktree,
            "TASK-001",
            test_executor_config("printf 'partial-fail'; exit 7"),
            Some(reporter.clone()),
        )
        .await
        .unwrap();
        assert!(!outcome.success);
        assert!(!outcome.timed_out);
        assert_eq!(outcome.exit_code, Some(7));
        reporter.finish().await.unwrap();
        assert_eq!(generic_log_text(&log_store, "TASK-001").await, "partial-fail");
    }

    #[tokio::test]
    async fn timeout_preserves_partial_log_and_existing_outcome() {
        let tmp = tempfile::tempdir().unwrap();
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let (log_store, reporter) = test_reporter(tmp.path(), "TASK-001").await;
        let mut config = test_executor_config("printf 'partial-before-timeout\\n'; sleep 30");
        config.executor.as_mut().unwrap().timeout_seconds = 1;
        config.permissions.as_mut().unwrap().allow.push("subprocess".into());
        let started = std::time::Instant::now();
        let outcome = execute_with_task_log(
            &isolated_executor(tmp.path()),
            &worktree,
            "TASK-001",
            config,
            Some(reporter.clone()),
        )
        .await
        .unwrap();
        assert!(outcome.timed_out, "output: {}", outcome.output);
        assert!(!outcome.success);
        assert_eq!(outcome.exit_code, None);
        assert_eq!(
            outcome.output,
            "executor timed out after 1s; process group terminated"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        reporter.finish().await.unwrap();
        assert_eq!(
            generic_log_text(&log_store, "TASK-001").await,
            "partial-before-timeout\n"
        );
    }

    #[tokio::test]
    async fn redacts_secret_split_across_stream_chunks() {
        let name = unique_secret_name("CHUNKED");
        let value = "chunked-secret-value";
        let secrets = TestStore::new(&[(&name, value)]);
        let tmp = tempfile::tempdir().unwrap();
        let (log_store, reporter) = test_reporter(tmp.path(), "TASK-001").await;
        let machine_config = tmp.path().join("config.toml");
        std::fs::write(
            &machine_config,
            format!("[secrets]\ninject = [\"{name}\"]\n"),
        )
        .unwrap();
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let executor = CommandExecutor::with_machine_config(secrets, machine_config)
            .with_task_logs_dir(tmp.path().join("task-logs"));
        let mut config = test_executor_config(
            "printf 'before chunked-'; sleep 0.1; printf 'secret-value after'",
        );
        config.permissions.as_mut().unwrap().allow.push("subprocess".into());
        let outcome = execute_with_task_log(
            &executor,
            &worktree,
            "TASK-001",
            config,
            Some(reporter.clone()),
        )
        .await
        .unwrap();
        assert!(outcome.success);
        assert_eq!(outcome.output, "before [REDACTED] after");
        reporter.finish().await.unwrap();
        let log = generic_log_text(&log_store, "TASK-001").await;
        assert_eq!(log, "before [REDACTED] after");
        assert!(!log.contains(value));
    }

    #[tokio::test]
    async fn permission_related_output_does_not_fail_successful_executor() {
        let tmp = tempfile::tempdir().unwrap();
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let (log_store, reporter) = test_reporter(tmp.path(), "TASK-001").await;
        let script = tmp.path().join("permission-output.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
cat >/dev/null
printf 'operation not permitted\nOperation not permitted\npermission denied\n'
printf 'Permission denied\n' >&2
printf 'sandbox-exec: initialization failed\n(deny file-write*)\n(deny network*)\n'
printf 'sandbox-'
sleep 0.05
printf 'exec: (deny'
sleep 0.05
printf ' network*)\n'
printf 'lower.contains("operation not permitted")\n'
printf 'work\n' > made.txt
"#,
        )
        .unwrap();
        let mut config = test_executor_config(&format!(
            "sh {}",
            shell_quote(&script.to_string_lossy())
        ));
        config.permissions.as_mut().unwrap().allow.push("subprocess".into());
        let outcome = execute_with_task_log(
            &isolated_executor(tmp.path()),
            &worktree,
            "TASK-001",
            config,
            Some(reporter.clone()),
        )
        .await
        .unwrap();
        assert!(outcome.success, "output: {}", outcome.output);
        assert_eq!(outcome.exit_code, Some(0));
        assert!(!outcome.timed_out);
        for phrase in [
            "operation not permitted",
            "Operation not permitted",
            "permission denied",
            "Permission denied",
            "sandbox-exec: initialization failed",
            "(deny file-write*)",
            "(deny network*)",
            "lower.contains(\"operation not permitted\")",
        ] {
            assert!(
                outcome.output.contains(phrase),
                "preview lost {phrase:?}: {}",
                outcome.output
            );
        }
        reporter.finish().await.unwrap();
        let log = generic_log_text(&log_store, "TASK-001").await;
        for phrase in ["Operation not permitted", "Permission denied", "(deny network*)"] {
            assert!(log.contains(phrase), "log lost {phrase:?}: {log}");
        }
        let events = log_store
            .query_task_logs("TASK-001", &crate::log_event::LogQuery::default())
            .await
            .unwrap();
        assert!(
            events.iter().any(|e| e.payload["text"]
                .as_str()
                .is_some_and(|text| text.contains("(deny file-write*)"))),
            "permission-related output must remain in diagnostic logs"
        );
    }

    #[tokio::test]
    async fn persistent_session_persists_despite_permission_related_output() {
        let tmp = tempfile::tempdir().unwrap();
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let script = tmp.path().join("session-output.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
cat >/dev/null
mkdir -p "$FACTORY_SESSION_DIR"
printf 'Operation not permitted\nPermission denied\n(deny file-write*)\n' > "$FACTORY_SESSION_DIR/mock.session"
printf 'Operation not permitted\n'
printf 'work\n' > made.txt
"#,
        )
        .unwrap();
        let mut config = base_config(&format!(
            "sh {}",
            shell_quote(&script.to_string_lossy())
        ));
        config.permissions.as_mut().unwrap().allow.push("subprocess".into());
        config.executor.as_mut().unwrap().session = SessionSection {
            mode: SessionMode::Persistent,
            start_args: None,
            resume_args: None,
        };
        let session_dir = tmp.path().join("session");
        let outcome = isolated_executor(tmp.path())
            .execute(
                ExecutionRequest::new(
                    "TASK-P".into(),
                    worktree,
                    "Implement feature X".into(),
                    tmp.path().join("spec.md"),
                    config,
                    &tmp.path().join(".factory/config.toml"),
                    &MachineConfig::default(),
                    &tmp.path().join("absent-machine-config.toml"),
                    1,
                    10,
                    SessionRequest {
                        mode: SessionMode::Persistent,
                        session_dir: session_dir.clone(),
                        session_id: None,
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();
        assert!(outcome.success, "output: {}", outcome.output);
        assert!(outcome.output.contains("Operation not permitted"));
        let session = outcome.session_id.expect("session persisted");
        assert_eq!(Path::new(&session), session_dir.join("mock.session"));
        assert!(Path::new(&session).exists());
    }

    #[tokio::test]
    async fn command_executor_injects_validation_guidance_only_when_configured() {
        for enabled in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let worktree = tmp.path().join("worktree");
            std::fs::create_dir_all(&worktree).unwrap();
            let script = tmp.path().join("prompt-agent.sh");
            std::fs::write(
                &script,
                r#"#!/bin/sh
cat > "prompt-$FACTORY_ATTEMPT.txt"
if [ "$1" = "--start" ]; then
  mkdir -p "$FACTORY_SESSION_DIR"
  printf 'session\n' > "$FACTORY_SESSION_DIR/agent.session"
fi
printf 'work\n' > work.txt
"#,
            )
            .unwrap();
            let mut config = base_config(&format!(
                "sh {}",
                shell_quote(&script.to_string_lossy())
            ));
            config.permissions.as_mut().unwrap().allow.push("subprocess".into());
            config.executor.as_mut().unwrap().session = SessionSection {
                mode: SessionMode::Persistent,
                start_args: Some("--start".into()),
                resume_args: Some("--resume".into()),
            };
            if enabled {
                config.validation.commands = vec!["cargo test".into()];
            }
            let executor = isolated_executor(tmp.path());
            let session_dir = tmp.path().join("session");
            let first = executor
                .execute(
                    ExecutionRequest::new(
                        "TASK-P".into(),
                        worktree.clone(),
                        "Implement feature X".into(),
                        tmp.path().join("spec.md"),
                        config.clone(),
                        &tmp.path().join(".factory/config.toml"),
                        &MachineConfig::default(),
                        &tmp.path().join("absent-machine-config.toml"),
                        1,
                        10,
                        SessionRequest {
                            mode: SessionMode::Persistent,
                            session_dir: session_dir.clone(),
                            session_id: None,
                        },
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
            assert!(first.success, "output: {}", first.output);
            let session_path = first.session_id.expect("session discovered");
            let second = executor
                .execute(
                    ExecutionRequest::new(
                        "TASK-P".into(),
                        worktree.clone(),
                        "Repair attempt prompt".into(),
                        tmp.path().join("spec.md"),
                        config.clone(),
                        &tmp.path().join(".factory/config.toml"),
                        &MachineConfig::default(),
                        &tmp.path().join("absent-machine-config.toml"),
                        2,
                        10,
                        SessionRequest {
                            mode: SessionMode::Persistent,
                            session_dir,
                            session_id: Some(session_path),
                        },
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
            assert!(second.success, "output: {}", second.output);
            for attempt in [1, 2] {
                let prompt = std::fs::read_to_string(
                    worktree.join(format!("prompt-{attempt}.txt")),
                )
                .unwrap();
                assert!(prompt.starts_with(GIT_OWNERSHIP_RULES));
                assert_eq!(prompt.matches(GIT_OWNERSHIP_RULES).count(), 1);
                assert_eq!(
                    prompt.matches(VALIDATION_GUIDANCE).count(),
                    usize::from(enabled),
                    "attempt {attempt} prompt: {prompt}"
                );
                assert_eq!(
                    prompt.contains("Code Factory is responsible for executing validation commands"),
                    enabled
                );
            }
        }
    }

    #[tokio::test]
    async fn distinct_tasks_have_distinct_log_events() {
        let tmp = tempfile::tempdir().unwrap();
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let executor = isolated_executor(tmp.path());
        let (log_store, reporter_one) = test_reporter(tmp.path(), "TASK-001").await;
        let (_, reporter_two) = test_reporter(tmp.path(), "TASK-002").await;
        execute_with_task_log(
            &executor,
            &worktree,
            "TASK-001",
            test_executor_config("printf one"),
            Some(reporter_one.clone()),
        )
        .await
        .unwrap();
        execute_with_task_log(
            &executor,
            &worktree,
            "TASK-002",
            test_executor_config("printf two"),
            Some(reporter_two.clone()),
        )
        .await
        .unwrap();
        reporter_one.finish().await.unwrap();
        reporter_two.finish().await.unwrap();
        assert_eq!(generic_log_text(&log_store, "TASK-001").await, "one");
        assert_eq!(generic_log_text(&log_store, "TASK-002").await, "two");
    }

    #[test]
    fn committed_project_config_cannot_grant_secret_access() {
        let text = r#"
[project]
name = "p"
[executor]
command = "true"
[secrets]
inject = ["TYPESAFE_API_KEY"]
"#;
        assert!(toml::from_str::<ProjectConfig>(text).is_err());
    }

    #[tokio::test]
    async fn unavailable_sandbox_stops_restricted_execution() {
        let tmp = tempfile::tempdir().unwrap();
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let executor = isolated_executor(tmp.path()).with_sandbox_override(false);
        let err = execute_with(
            &executor,
            &worktree,
            test_executor_config("touch should-not-exist"),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, FactoryError::SandboxUnavailable { .. }));
        assert!(err.to_string().contains("sandbox"));
        assert!(!worktree.join("should-not-exist").exists());
    }

    #[test]
    fn factory_sandbox_zero_disables_sandbox_availability() {
        if std::env::var_os("FACTORY_SANDBOX_ZERO_CHILD").is_some() {
            std::env::set_var("FACTORY_SANDBOX", "0");
            let worktree = tempfile::tempdir().unwrap();
            let config = test_executor_config("true");
            assert!(matches!(
                crate::sandbox::prepare(
                    config.permissions.as_ref().unwrap(),
                    worktree.path(),
                    "true",
                    false,
                ),
                Err(FactoryError::SandboxUnavailable { .. })
            ));
            return;
        }
        let exe = std::env::current_exe().unwrap();
        let output = std::process::Command::new(exe)
            .arg("factory_sandbox_zero_disables_sandbox_availability")
            .env("FACTORY_SANDBOX_ZERO_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    async fn stateless_executor_runs_fresh_without_session_env_or_args() {
        let tmp = tempfile::tempdir().unwrap();
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let mut config = base_config(
            "printf '%s|%s' \"${FACTORY_SESSION_DIR-unset}\" \"${FACTORY_SESSION_PATH-unset}\" > env.txt",
        );
        config.executor.as_mut().unwrap().session = SessionSection {
            mode: SessionMode::Stateless,
            start_args: Some("--should-not-appear".into()),
            resume_args: Some("--should-not-appear-resume".into()),
        };
        let outcome = execute_with(&isolated_executor(tmp.path()), &worktree, config)
            .await
            .unwrap();
        assert!(outcome.success);
        assert_eq!(outcome.session_id, None);
        assert_eq!(
            std::fs::read_to_string(worktree.join("env.txt")).unwrap(),
            "unset|unset"
        );
    }

    #[tokio::test]
    async fn persistent_executor_creates_and_resumes_exact_session() {
        let tmp = tempfile::tempdir().unwrap();
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let script = tmp.path().join("session-agent.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
spec=$(cat)
case "$1" in
  --session-dir=*)
    dir=${1#--session-dir=}
    mkdir -p "$dir"
    printf 'INITIAL\n%s\n' "$spec" > "$dir/agent.session"
    ;;
  --resume=*)
    path=${1#--resume=}
    if [ ! -f "$path" ]; then
      echo "cannot find session $path" >&2
      exit 9
    fi
    printf 'REPAIR\n%s\n' "$spec" >> "$path"
    ;;
  *)
    echo "unexpected args: $*" >&2
    exit 8
    ;;
esac
printf 'ok\n' > done.txt
"#,
        )
        .unwrap();
        let mut config = base_config(&format!("sh {}", shell_quote(&script.to_string_lossy())));
        config.permissions.as_mut().unwrap().allow.push("subprocess".into());
        config.executor.as_mut().unwrap().session = SessionSection {
            mode: SessionMode::Persistent,
            start_args: Some(r#"--session-dir="$FACTORY_SESSION_DIR""#.into()),
            resume_args: Some(r#"--resume="$FACTORY_SESSION_PATH""#.into()),
        };
        let executor = isolated_executor(tmp.path());
        let session_dir = tmp.path().join("session");
        let initial = executor
            .execute(
                ExecutionRequest::new(
                    "TASK-P".into(),
                    worktree.clone(),
                    "Implement feature X".into(),
                    tmp.path().join("spec.md"),
                    config.clone(),
                    &tmp.path().join(".factory/config.toml"),
                    &MachineConfig::default(),
                    &tmp.path().join("absent-machine-config.toml"),
                    1,
                    10,
                    SessionRequest {
                        mode: SessionMode::Persistent,
                        session_dir: session_dir.clone(),
                        session_id: None,
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();
        assert!(initial.success, "{}", initial.output);
        let session_path = initial.session_id.expect("session discovered");
        assert!(Path::new(&session_path).exists());
        let first_content = std::fs::read_to_string(&session_path).unwrap();
        assert!(first_content.contains("INITIAL"));
        assert!(first_content.contains("Implement feature X"));
        assert!(first_content.contains("Code Factory Git ownership rules"));

        let repair = executor
            .execute(
                ExecutionRequest::new(
                    "TASK-P".into(),
                    worktree.clone(),
                    "Validation failed: expected 1 got 2".into(),
                    tmp.path().join("spec.md"),
                    config.clone(),
                    &tmp.path().join(".factory/config.toml"),
                    &MachineConfig::default(),
                    &tmp.path().join("absent-machine-config.toml"),
                    2,
                    10,
                    SessionRequest {
                        mode: SessionMode::Persistent,
                        session_dir: session_dir.clone(),
                        session_id: Some(session_path.clone()),
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();
        assert!(repair.success, "{}", repair.output);
        assert_eq!(repair.session_id.as_deref(), Some(session_path.as_str()));
        let content = std::fs::read_to_string(&session_path).unwrap();
        assert!(content.contains("INITIAL"));
        assert!(content.contains("REPAIR"));
        assert!(content.contains("Validation failed: expected 1 got 2"));
    }

    #[tokio::test]
    async fn persistent_executor_missing_recorded_session_is_error() {
        let tmp = tempfile::tempdir().unwrap();
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let mut config = base_config("touch should-not-run");
        config.executor.as_mut().unwrap().session = SessionSection {
            mode: SessionMode::Persistent,
            start_args: Some("--start".into()),
            resume_args: Some("--resume".into()),
        };
        let missing = tmp.path().join("missing.session");
        let err = isolated_executor(tmp.path())
            .execute(
                ExecutionRequest::new(
                    "TASK-P".into(),
                    worktree.clone(),
                    "repair".into(),
                    tmp.path().join("spec.md"),
                    config,
                    &tmp.path().join(".factory/config.toml"),
                    &MachineConfig::default(),
                    &tmp.path().join("absent-machine-config.toml"),
                    2,
                    10,
                    SessionRequest {
                        mode: SessionMode::Persistent,
                        session_dir: tmp.path().join("session"),
                        session_id: Some(missing.to_string_lossy().to_string()),
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, FactoryError::Session(_)), "{err}");
        assert!(err.to_string().contains("restore"), "{err}");
        assert!(!worktree.join("should-not-run").exists());
    }

    /// Replaces the template's omp command body with a mock executable while
    /// keeping the multiline TOML shape and trailing whitespace.
    fn template_with_mock_command(template: &str, mock: &Path) -> String {
        let (head, rest) = template.split_once("command = \"\"\"\n").unwrap();
        let (_, tail) = rest.split_once("\n\"\"\"").unwrap();
        format!(
            "{head}command = \"\"\"\nsh {} \n\"\"\"{tail}",
            shell_quote(&mock.to_string_lossy())
        )
    }

    const MOCK_AGENT: &str = r#"#!/bin/sh
cat >/dev/null
if [ "$#" -gt 0 ]; then printf '%s\n' "$@" > args.txt; else : > args.txt; fi
if [ -n "${FACTORY_SESSION_PATH:-}" ] && [ ! -f "$FACTORY_SESSION_PATH" ]; then
  echo "missing session $FACTORY_SESSION_PATH" >&2
  exit 9
fi
if [ -n "${FACTORY_SESSION_DIR:-}" ]; then
  printf 'session\n' > "$FACTORY_SESSION_DIR/mock.session"
fi
"#;

    fn read_args(worktree: &Path) -> Vec<String> {
        std::fs::read_to_string(worktree.join("args.txt"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Writes the mock executable under a directory whose name contains a
    /// space, so the configured command also exercises shell quoting.
    fn write_mock_agent(dir: &Path) -> PathBuf {
        let agent_dir = dir.join("agent dir");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let mock = agent_dir.join("mock agent.sh");
        std::fs::write(&mock, MOCK_AGENT).unwrap();
        mock
    }

    fn resolved_template_config(config_text: &str) -> ProjectConfig {
        let mut config: ProjectConfig = toml::from_str(config_text).unwrap();
        config.validate().unwrap();
        let catalog = crate::config::ExecutorCatalog::new(&config, &Default::default()).unwrap();
        config.executor = Some(catalog.resolve(None).unwrap().executor);
        config
    }

    /// Persistent multiline command (trailing spaces + newline, paths with
    /// spaces): /bin/sh must deliver the session arguments to the mock
    /// executable itself, not run them as a separate command (exit 127).
    async fn persistent_multiline_command_delivers_session_args(
        config_text: &str,
        tag: &str,
        tmp: &Path,
    ) {
        let mut config = resolved_template_config(config_text);
        assert!(config.executor.as_ref().unwrap().session.is_persistent());
        config.permissions.as_mut().unwrap().allow.push("subprocess".into());
        let worktree = tmp.join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let session_dir = tmp.join("session dir");
        let executor = isolated_executor(tmp);

        let initial = executor
            .execute(
                ExecutionRequest::new(
                    format!("TASK-{tag}"),
                    worktree.clone(),
                    "Implement feature X".into(),
                    tmp.join("spec.md"),
                    config.clone(),
                    &tmp.join(".factory/config.toml"),
                    &MachineConfig::default(),
                    &tmp.join("absent-machine-config.toml"),
                    1,
                    10,
                    SessionRequest {
                        mode: SessionMode::Persistent,
                        session_dir: session_dir.clone(),
                        session_id: None,
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();
        assert!(initial.success, "output: {}", initial.output);
        assert_eq!(
            read_args(&worktree),
            vec![format!("--session-dir={}", session_dir.display())],
            "initial run receives --session-dir as one argument"
        );
        let session_path = initial.session_id.expect("session discovered");
        assert_eq!(Path::new(&session_path), session_dir.join("mock.session").as_path());

        let repair = executor
            .execute(
                ExecutionRequest::new(
                    format!("TASK-{tag}"),
                    worktree.clone(),
                    "Validation failed".into(),
                    tmp.join("spec.md"),
                    config,
                    &tmp.join(".factory/config.toml"),
                    &MachineConfig::default(),
                    &tmp.join("absent-machine-config.toml"),
                    2,
                    10,
                    SessionRequest {
                        mode: SessionMode::Persistent,
                        session_dir,
                        session_id: Some(session_path.clone()),
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();
        assert!(repair.success, "output: {}", repair.output);
        assert_eq!(
            read_args(&worktree),
            vec![format!("--resume={session_path}")],
            "repair run receives --resume for the same session"
        );
        assert_eq!(repair.session_id.as_deref(), Some(session_path.as_str()));
    }

    #[tokio::test]
    async fn template_multiline_command_delivers_session_args() {
        let template = ProjectConfig::template("demo");
        let tmp = tempfile::tempdir().unwrap();
        let mock = write_mock_agent(tmp.path());
        let config_text = template_with_mock_command(&template, &mock);
        let parsed: ProjectConfig = toml::from_str(&config_text).unwrap();
        let parsed_executor = &parsed.executors["local"];
        assert!(
            parsed_executor.command.ends_with(" \n"),
            "fixture must keep the template trailing whitespace: {:?}",
            parsed_executor.command
        );
        persistent_multiline_command_delivers_session_args(&config_text, "ML", tmp.path())
            .await;
    }

    #[tokio::test]
    async fn crlf_template_multiline_command_delivers_session_args() {
        let template = ProjectConfig::template("demo");
        let tmp = tempfile::tempdir().unwrap();
        let mock = write_mock_agent(tmp.path());
        let config_text =
            template_with_mock_command(&template, &mock).replace('\n', "\r\n");
        let parsed: ProjectConfig = toml::from_str(&config_text).unwrap();
        let parsed_executor = &parsed.executors["local"];
        assert!(
            parsed_executor.command.ends_with(" \r\n"),
            "CRLF fixture must keep trailing whitespace: {:?}",
            parsed_executor.command
        );
        persistent_multiline_command_delivers_session_args(&config_text, "MLCRLF", tmp.path())
            .await;
    }

    #[tokio::test]
    async fn stateless_multiline_command_with_trailing_newline_stays_compatible() {
        let tmp = tempfile::tempdir().unwrap();
        let mock = write_mock_agent(tmp.path());
        let config_text =
            template_with_mock_command(&ProjectConfig::template("demo"), &mock);
        let mut config = resolved_template_config(&config_text);
        config.executor.as_mut().unwrap().session = SessionSection::default();
        config.permissions.as_mut().unwrap().allow.push("subprocess".into());
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();

        let outcome = execute_with(&isolated_executor(tmp.path()), &worktree, config)
            .await
            .unwrap();
        assert!(outcome.success, "output: {}", outcome.output);
        assert_eq!(outcome.session_id, None);
        assert!(read_args(&worktree).is_empty());
    }
}
