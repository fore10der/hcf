use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{FactoryError, Result};

/// Per-project configuration stored at `.factory/config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub project: ProjectSection,
    pub executor: ExecutorSection,
    #[serde(default)]
    pub validation: ValidationSection,
    #[serde(default)]
    pub permissions: PermissionSection,
    #[serde(default)]
    pub logging: LoggingSection,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectSection {
    pub name: String,
    /// Local base branch. Defaults to `main`.
    #[serde(default = "default_base_branch")]
    pub base_branch: String,
}

fn default_base_branch() -> String {
    "main".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutorSection {
    /// Command run as an unattended subprocess inside the worktree.
    pub command: String,
    /// Wall-clock limit for one executor invocation.
    #[serde(default = "default_executor_timeout")]
    pub timeout_seconds: u64,
    /// Total attempts including the initial implementation (1 = no repairs).
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
    /// Extra environment variables for the executor (values are names or
    /// literal values; no plaintext API credentials are stored by default).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Optional persistent conversation integration. Missing section means
    /// stateless execution.
    #[serde(default)]
    pub session: SessionSection,
}

fn default_executor_timeout() -> u64 {
    28_800
}

fn default_max_attempts() -> u32 {
    10
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    /// Fresh executor invocation for every attempt.
    #[default]
    Stateless,
    /// One conversation created for the initial implementation and resumed
    /// for repairs.
    Persistent,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionSection {
    #[serde(default)]
    pub mode: SessionMode,
    /// Optional shell arguments appended to the executor command for the
    /// initial invocation. `$FACTORY_SESSION_DIR` is set to a dedicated
    /// per-task directory.
    #[serde(default)]
    pub start_args: Option<String>,
    /// Optional shell arguments appended to the executor command when
    /// resuming an existing conversation. `$FACTORY_SESSION_PATH` names the
    /// persisted session artifact.
    #[serde(default)]
    pub resume_args: Option<String>,
}

impl SessionSection {
    pub fn is_persistent(&self) -> bool {
        self.mode == SessionMode::Persistent
    }

    pub fn start_args(&self) -> &str {
        self.start_args.as_deref().unwrap_or("").trim()
    }

    pub fn resume_args(&self) -> &str {
        self.resume_args.as_deref().unwrap_or("").trim()
    }
}

/// Runner adapter used to interpret one validation command's output and
/// exit status. `Auto` recognizes common test-invocation shapes; `Generic`
/// uses exit status only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ValidationRunner {
    #[default]
    Auto,
    Generic,
    Cargo,
    Pytest,
    Jest,
    Vitest,
    #[serde(alias = "go")]
    GoTest,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidationSection {
    /// Commands run after every implementation or repair attempt.
    /// Empty means validation is skipped.
    #[serde(default)]
    pub commands: Vec<String>,
    /// Maximum wall-clock time for each validation command.
    #[serde(default = "default_validation_timeout")]
    pub timeout_seconds: u64,
    /// Output adapter for validation commands.
    #[serde(default)]
    pub runner: ValidationRunner,
}

fn default_validation_timeout() -> u64 {
    3_600
}

/// Executor output interpretation and structured-log capture settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggingSection {
    /// Executor output format. `text` captures generic stdout/stderr;
    /// `omp-json` consumes OMP's line-delimited JSON event stream.
    pub format: LoggingFormat,
    /// Persist thinking events explicitly emitted by the executor.
    pub thoughts: bool,
    /// Persist structured tool invocation events.
    pub tools: bool,
    /// Include complete tool results in tool events.
    pub tool_results: bool,
    /// Persist validation command events.
    pub validation: bool,
}

impl Default for LoggingSection {
    fn default() -> Self {
        Self {
            format: LoggingFormat::Text,
            thoughts: false,
            tools: true,
            tool_results: true,
            validation: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoggingFormat {
    Text,
    OmpJson,
}

impl<'de> Deserialize<'de> for LoggingSection {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            #[serde(default)]
            format: Option<LoggingFormat>,
            #[serde(default)]
            thoughts: Option<bool>,
            #[serde(default)]
            tools: Option<bool>,
            #[serde(default)]
            tool_results: Option<bool>,
            #[serde(default)]
            validation: Option<bool>,
        }
        let raw = Raw::deserialize(deserializer)?;
        let defaults = LoggingSection::default();
        Ok(LoggingSection {
            format: raw.format.unwrap_or(defaults.format),
            thoughts: raw.thoughts.unwrap_or(defaults.thoughts),
            tools: raw.tools.unwrap_or(defaults.tools),
            tool_results: raw.tool_results.unwrap_or(defaults.tool_results),
            validation: raw.validation.unwrap_or(defaults.validation),
        })
    }
}

impl Serialize for LoggingSection {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("LoggingSection", 5)?;
        state.serialize_field("format", &self.format)?;
        state.serialize_field("thoughts", &self.thoughts)?;
        state.serialize_field("tools", &self.tools)?;
        state.serialize_field("tool_results", &self.tool_results)?;
        state.serialize_field("validation", &self.validation)?;
        state.end()
    }
}

impl Serialize for LoggingFormat {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(match self {
            LoggingFormat::Text => "text",
            LoggingFormat::OmpJson => "omp-json",
        })
    }
}

impl<'de> Deserialize<'de> for LoggingFormat {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        match value.as_str() {
            "text" => Ok(LoggingFormat::Text),
            "omp-json" => Ok(LoggingFormat::OmpJson),
            other => Err(serde::de::Error::custom(format!(
                "unsupported logging format '{other}'; expected 'text' or 'omp-json'"
            ))),
        }
    }
}

impl Default for ValidationSection {
    fn default() -> Self {
        Self {
            commands: Vec::new(),
            timeout_seconds: default_validation_timeout(),
            runner: ValidationRunner::Auto,
        }
    }
}

/// Permitted operations for the executor.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionSection {
    /// Operations the executor may perform. Unsupported operations fail
    /// without waiting for interactive authorization.
    #[serde(default = "default_allowed_ops")]
    pub allow: Vec<String>,
}

impl Default for PermissionSection {
    fn default() -> Self {
        Self {
            allow: default_allowed_ops(),
        }
    }
}

fn default_allowed_ops() -> Vec<String> {
    vec!["file_write".to_string(), "network".to_string()]
}

/// Canonical set of recognised operations (R29).
pub const KNOWN_OPERATIONS: &[&str] = &[
    "file_write",
    "git_read",
    "git_commit",
    "network",
    "subprocess",
];

impl PermissionSection {
    pub fn is_allowed(&self, op: &str) -> bool {
        self.allow.iter().any(|a| a == op)
    }
}

impl ProjectConfig {
    pub fn config_path(repo: &Path) -> PathBuf {
        repo.join(".factory").join("config.toml")
    }

    pub fn load(repo: &Path) -> Result<Self> {
        let path = Self::config_path(repo);
        let text = std::fs::read_to_string(&path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                FactoryError::InvalidConfig {
                    path: path.display().to_string(),
                    message: "file not found; run `factory init` in this repository".to_string(),
                }
            } else {
                FactoryError::InvalidConfig {
                    path: path.display().to_string(),
                    message: e.to_string(),
                }
            }
        })?;
        let cfg: ProjectConfig = toml::from_str(&text).map_err(|e| FactoryError::InvalidConfig {
            path: path.display().to_string(),
            message: e.to_string(),
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if self.project.name.trim().is_empty() {
            return Err(FactoryError::user("project.name must not be empty"));
        }
        if self.executor.command.trim().is_empty() {
            return Err(FactoryError::user("executor.command must not be empty"));
        }
        if self.executor.max_attempts == 0 {
            return Err(FactoryError::user(
                "executor.max_attempts must be greater than 0 (at least one attempt is required)",
            ));
        }
        if self.executor.timeout_seconds == 0 {
            return Err(FactoryError::user(
                "executor.timeout_seconds must be greater than 0",
            ));
        }
        if self.validation.timeout_seconds == 0 {
            return Err(FactoryError::user(
                "validation.timeout_seconds must be greater than 0",
            ));
        }
        for op in &self.permissions.allow {
            if !KNOWN_OPERATIONS.contains(&op.as_str()) {
                return Err(FactoryError::UnsupportedOperation {
                    name: op.clone(),
                    supported: KNOWN_OPERATIONS.iter().map(|s| s.to_string()).collect(),
                });
            }
        }
        Ok(())
    }

    /// Default configuration template written by `factory init`.
    pub fn template(name: &str) -> String {
        format!(
            r###"# Code Factory project configuration
# Documentation: docs/project-setup.md

[project]
name = "{name}"
base_branch = "main"

[executor]
# Command run unattended inside the task worktree. It receives the task
# instructions on stdin and the original specification at $FACTORY_SPEC_PATH.
command = """
omp --print --mode=json \
  --model=local-llm/qfn3.8 \
  --no-extensions \
  -e "$HOME/.omp/jevstice" \
  --no-lsp \
  --append-system-prompt='You must actively use Jevstice throughout implementation. \
  Call jev_* tools directly as native OMP tools with structured arguments. \
  Do not search for them using shell commands or JavaScript enumeration. \
  Before editing, call jev_requirements with an items array containing one \
  {{text, source}} per requirement, using exact user quotes for source. \
  Only report a tool as unavailable if an actual invocation confirms it, and include the error. \
  Report skipped checks and inconclusive verdicts separately. \
  Before implementing a complex change, call jev_plan_review. \
  When uncertain about a decision, call jev_consult. \
  During substantial implementation, call jev_course_check. \
  Before finishing, call jev_review and jev_acceptance. \
  Investigate actionable findings and correct confirmed defects. \
  Jevstice verdicts are diagnostic. Continue working if checks are unavailable. \
  Never claim verification that was not performed.' \
  --tools=read,write,edit,grep,glob,\
jev_triage,jev_search_relevance,jev_fact_check,\
jev_requirements,jev_plan_review,jev_consult,\
jev_context,jev_course_check,jev_acceptance,\
jev_review,jev_reaim,jev_text_review,\
jev_anti_slop,jev_issue,jev_todo
"""
timeout_seconds = 28800
max_attempts = 10
# Credentials are read from the environment, never stored here in plaintext.
# [executor.env]
# PATH_EXTRA = "/opt/homebrew/bin"

[executor.session]
mode = "persistent"
start_args = '--session-dir="$FACTORY_SESSION_DIR"'
resume_args = '--resume="$FACTORY_SESSION_PATH"'

[validation]
# Commands run independently by Factory after every attempt. Empty means
# validation is skipped. Recognised runner adapters: auto, generic, cargo,
# pytest, jest, vitest, gotest.
commands = []
timeout_seconds = 3600

[permissions]
# Recognised operations: file_write, git_read, git_commit, network, subprocess.
# Operations outside this list fail execution without interactive prompting.
# Executors never modify Git metadata or history; Code Factory owns every
# commit regardless of this list, so git_commit grants no commit ability.
allow = ["file_write", "network"]

[logging]
# Execution output format: "text" (generic stdout/stderr) or "omp-json"
# (structured OMP JSON event stream; requires --mode=json in command).
format = "omp-json"
thoughts = true
tools = true
tool_results = true
validation = true
"###
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_parses_with_agreed_defaults() {
        let template = ProjectConfig::template("demo");
        let config: ProjectConfig = toml::from_str(&template).unwrap();
        config.validate().unwrap();
        assert_eq!(config.project.name, "demo");
        assert_eq!(config.project.base_branch, "main");
        assert_eq!(config.executor.timeout_seconds, 28_800);
        assert_eq!(config.executor.max_attempts, 10);
        assert_eq!(config.executor.session.mode, SessionMode::Persistent);
        assert_eq!(
            config.executor.session.resume_args(),
            r#"--resume="$FACTORY_SESSION_PATH""#
        );
        assert!(config.executor.command.starts_with("omp --print"));
        assert!(config.executor.command.contains("--no-extensions"));
        assert!(config.executor.command.contains("--no-lsp"));
        assert!(config.executor.command.contains("-e \"$HOME/.omp/jevstice\""));
        for tool in [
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
        ] {
            assert!(
                config
                    .executor
                    .command
                    .contains(&format!("{tool},"))
                    || config.executor.command.contains(&format!("{tool}\n"))
                    || config.executor.command.contains(&format!("{tool} "))
                    || config.executor.command.ends_with(tool),
                "missing tool {tool} in {}",
                config.executor.command
            );
        }
        let (_, tools) = config.executor.command.split_once("--tools=").unwrap();
        for forbidden in ["bash", "shell", "eval", "python", "task", "subagent"] {
            assert!(
                !tools.trim().split(',').any(|name| name == forbidden),
                "unexpected tool {forbidden}"
            );
        }
        assert!(config.validation.commands.is_empty());
        assert_eq!(config.validation.timeout_seconds, 3_600);
        assert_eq!(config.permissions.allow, vec!["file_write", "network"]);
        assert_eq!(config.logging.format, LoggingFormat::OmpJson);
        assert!(config.logging.thoughts);
        assert!(config.logging.tools);
        assert!(config.logging.tool_results);
        assert!(config.logging.validation);
        assert!(config.executor.command.contains("--mode=json"));
    }

    #[test]
    fn legacy_config_defaults_new_fields() {
        let text = r#"
[project]
name = "legacy"
[executor]
command = "my-agent --run"
[validation]
commands = ["make test"]
"#;
        let config: ProjectConfig = toml::from_str(text).unwrap();
        config.validate().unwrap();
        assert_eq!(config.project.base_branch, "main");
        assert_eq!(config.executor.timeout_seconds, 28_800);
        assert_eq!(config.executor.max_attempts, 10);
        assert_eq!(config.executor.session.mode, SessionMode::Stateless);
        assert_eq!(config.validation.timeout_seconds, 3_600);
        assert_eq!(config.validation.runner, ValidationRunner::Auto);
        assert_eq!(config.permissions.allow, vec!["file_write", "network"]);
        assert_eq!(config.logging.format, LoggingFormat::Text);
        assert!(!config.logging.thoughts);
        assert!(config.logging.tools);
        assert!(config.logging.tool_results);
        assert!(config.logging.validation);
    }

    #[test]
    fn zero_max_attempts_is_rejected() {
        let text = r#"
[project]
name = "p"
[executor]
command = "true"
max_attempts = 0
"#;
        let config: ProjectConfig = toml::from_str(text).unwrap();
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("max_attempts"), "{err}");
    }

    #[test]
    fn custom_stateless_executor_config_parses() {
        let text = r#"
[project]
name = "p"
[executor]
command = "my-coding-agent --non-interactive"
timeout_seconds = 28800
max_attempts = 10
[executor.session]
mode = "stateless"
[validation]
commands = ["make test"]
timeout_seconds = 3600
"#;
        let config: ProjectConfig = toml::from_str(text).unwrap();
        config.validate().unwrap();
        assert_eq!(config.executor.command, "my-coding-agent --non-interactive");
        assert!(!config.executor.session.is_persistent());
    }
}
