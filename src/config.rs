use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{FactoryError, Result};
use crate::secrets::MachineConfig;

/// Per-project configuration stored at `.factory/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub project: ProjectSection,
    /// Compatibility executor section. Exposed as the reserved `legacy`
    /// alias; omitted when the project relies on named executors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<ExecutorSection>,
    /// Project-local named executor overrides. A project definition replaces
    /// the whole matching global definition.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub executors: BTreeMap<String, ExecutorSection>,
    #[serde(default)]
    pub validation: ValidationSection,
    /// Optional Advisor review configuration. Project fields override
    /// corresponding global fields; omitted fields are inherited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor: Option<AdvisorSection>,
    /// Explicit project permissions replace global permissions. Omission is
    /// distinct from an explicitly empty `allow` list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<PermissionSection>,
    #[serde(default)]
    pub logging: LoggingSection,
}

/// Optional independent planning/review Advisor section in machine and
/// project configuration. Omitted fields inherit from the other level.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdvisorSection {
    /// Explicit enable/disable switch. A configured executor alias enables
    /// review by default; `false` disables review even when inherited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Executor alias used for independent review invocations. Never
    /// implicitly substituted with the implementation executor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<String>,
    /// Maximum number of completed review rounds in one run. Defaults to 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rounds: Option<u32>,
    /// When true, exhausted blockers fail the task instead of finalizing
    /// with visible unresolved warnings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
}

/// Effective Advisor policy after project-over-global field resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AdvisorPolicy {
    pub enabled: bool,
    pub executor: Option<String>,
    pub max_rounds: u32,
    pub strict: bool,
}

/// Resolved Advisor reviewer and effective policy for one task execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAdvisor {
    pub alias: String,
    pub source: ExecutorSource,
    pub executor: ExecutorSection,
    pub policy: AdvisorPolicy,
}

/// Complete effective Advisor configuration for a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdvisorResolution {
    pub enabled: bool,
    pub policy: AdvisorPolicy,
    pub resolved: Option<ResolvedAdvisor>,
}

/// Resolve effective Advisor settings from project and machine configuration.
///
/// An absent effective section or explicit `enabled = false` resolves to
/// disabled with no reviewer. When enabled, an explicitly configured,
/// resolvable executor alias and a positive round limit are required.
pub fn resolve_advisor(
    project: &ProjectConfig,
    machine: &crate::secrets::MachineConfig,
    catalog: &ExecutorCatalog,
) -> Result<AdvisorResolution> {
    let project_section = project.advisor.as_ref();
    let global_section = machine.advisor.as_ref();
    let section_present = |section: Option<&AdvisorSection>| {
        section
            .map(|a| {
                a.enabled.is_some()
                    || a.executor.is_some()
                    || a.max_rounds.is_some()
                    || a.strict.is_some()
            })
            .unwrap_or(false)
    };
    let present = section_present(project_section) || section_present(global_section);
    if !present {
        return Ok(AdvisorResolution {
            enabled: false,
            policy: AdvisorPolicy {
                enabled: false,
                executor: None,
                max_rounds: 0,
                strict: false,
            },
            resolved: None,
        });
    }
    let enabled_opt = project_section
        .and_then(|a| a.enabled)
        .or_else(|| global_section.and_then(|a| a.enabled));
    let alias_opt = project_section
        .and_then(|a| a.executor.clone())
        .or_else(|| global_section.and_then(|a| a.executor.clone()));
    let configured_rounds = project_section
        .and_then(|a| a.max_rounds)
        .or_else(|| global_section.and_then(|a| a.max_rounds));
    let strict = project_section
        .and_then(|a| a.strict)
        .or_else(|| global_section.and_then(|a| a.strict))
        .unwrap_or(false);
    if let Some(alias) = &alias_opt {
        if alias.trim().is_empty() {
            return Err(FactoryError::user(
                "advisor.executor must not be empty; remove enabled review or name a configured executor alias",
            ));
        }
    }
    if configured_rounds == Some(0) {
        return Err(FactoryError::user(
            "advisor.max_rounds must be greater than 0",
        ));
    }
    if enabled_opt == Some(false) {
        return Ok(AdvisorResolution {
            enabled: false,
            policy: AdvisorPolicy {
                enabled: false,
                executor: alias_opt,
                max_rounds: 0,
                strict,
            },
            resolved: None,
        });
    }
    let max_rounds = configured_rounds.unwrap_or(3);
    if max_rounds == 0 {
        return Err(FactoryError::user(
            "advisor.max_rounds must be greater than 0",
        ));
    }
    let Some(alias) = alias_opt else {
        return Err(FactoryError::user(
            "advisor.executor must name a configured executor alias when advisory review is enabled",
        ));
    };
    let resolved = catalog.resolve(Some(&alias)).map_err(|e| {
        FactoryError::user(format!(
            "advisor.executor '{alias}' is not a resolvable executor alias: {e}"
        ))
    })?;
    let policy = AdvisorPolicy {
        enabled: true,
        executor: Some(resolved.alias.clone()),
        max_rounds,
        strict,
    };
    Ok(AdvisorResolution {
        enabled: true,
        policy: policy.clone(),
        resolved: Some(ResolvedAdvisor {
            alias: resolved.alias.clone(),
            source: resolved.source,
            executor: resolved.executor,
            policy,
        }),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectSection {
    pub name: String,
    /// Local base branch. Defaults to `main`.
    #[serde(default = "default_base_branch")]
    pub base_branch: String,
    /// Named executor selected when a submission does not request one
    /// explicitly. Falls back to the legacy `[executor]` section and then to
    /// the global default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_executor: Option<String>,
}

fn default_base_branch() -> String {
    "main".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutorSection {
    /// Optional human-readable description shown by executor discovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionSection {
    #[serde(default)]
    pub mode: SessionMode,
    /// Optional shell arguments appended to the executor command for the
    /// initial invocation. `$FACTORY_SESSION_DIR` is set to a dedicated
    /// per-task directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_args: Option<String>,
    /// Optional shell arguments appended to the executor command when
    /// resuming an existing conversation. `$FACTORY_SESSION_PATH` names the
    /// persisted session artifact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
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

impl ExecutorSection {
    /// Validate one executor definition using the historical `[executor]`
    /// message prefix for project compatibility.
    pub fn validate(&self) -> Result<()> {
        self.validate_named("executor")
    }

    pub fn validate_named(&self, prefix: &str) -> Result<()> {
        if self.command.trim().is_empty() {
            return Err(FactoryError::user(format!(
                "{prefix}.command must not be empty"
            )));
        }
        if self.max_attempts == 0 {
            return Err(FactoryError::user(format!(
                "{prefix}.max_attempts must be greater than 0 (at least one attempt is required)"
            )));
        }
        if self.timeout_seconds == 0 {
            return Err(FactoryError::user(format!(
                "{prefix}.timeout_seconds must be greater than 0"
            )));
        }
        Ok(())
    }
}

/// Where an effective executor alias definition came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutorSource {
    Project,
    Global,
}

impl ExecutorSource {
    pub fn as_str(self) -> &'static str {
        match self {
            ExecutorSource::Project => "project",
            ExecutorSource::Global => "global",
        }
    }
}

/// Shared discovery metadata for one effective executor alias.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExecutorMetadata {
    pub alias: String,
    pub source: ExecutorSource,
    pub description: Option<String>,
    pub timeout_seconds: u64,
    pub max_attempts: u32,
    pub default: bool,
}

/// A selected executor alias together with its fully defaulted settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedExecutor {
    pub alias: String,
    pub source: ExecutorSource,
    pub description: Option<String>,
    pub executor: ExecutorSection,
    pub default: bool,
}

impl ResolvedExecutor {
    pub fn metadata(&self) -> ExecutorMetadata {
        ExecutorMetadata {
            alias: self.alias.clone(),
            source: self.source,
            description: self.description.clone(),
            timeout_seconds: self.executor.timeout_seconds,
            max_attempts: self.executor.max_attempts,
            default: self.default,
        }
    }
}

/// Effective executor aliases across global and project configuration.
///
/// Project aliases replace the whole matching global definition. Resolution
/// precedence is explicit alias, project default, project `[executor]`
/// (`legacy`), global default, then error. Unknown selected aliases never
/// fall through.
#[derive(Debug, Clone)]
pub struct ExecutorCatalog {
    aliases: BTreeMap<String, ResolvedExecutor>,
    default_alias: Option<String>,
}

impl ExecutorCatalog {
    pub fn new(project: &ProjectConfig, machine: &MachineConfig) -> Result<Self> {
        let mut aliases: BTreeMap<String, ResolvedExecutor> = BTreeMap::new();
        for (alias, definition) in &machine.executors {
            if alias.trim().is_empty() {
                return Err(FactoryError::user("executor alias must not be empty"));
            }
            if alias == "legacy" {
                return Err(FactoryError::user(
                    "executor alias 'legacy' is reserved for project compatibility; define [executor] or [executors.legacy] in the project configuration",
                ));
            }
            definition.validate_named(&format!("executors.{alias}"))?;
            aliases.insert(
                alias.clone(),
                ResolvedExecutor {
                    alias: alias.clone(),
                    source: ExecutorSource::Global,
                    description: definition.description.clone(),
                    executor: definition.clone(),
                    default: false,
                },
            );
        }
        for (alias, definition) in &project.executors {
            if alias.trim().is_empty() {
                return Err(FactoryError::user("executor alias must not be empty"));
            }
            if alias == "legacy" && project.executor.is_some() {
                return Err(FactoryError::user(
                    "conflicting executor definitions: project defines both [executor] and [executors.legacy]",
                ));
            }
            definition.validate_named(&format!("executors.{alias}"))?;
            aliases.insert(
                alias.clone(),
                ResolvedExecutor {
                    alias: alias.clone(),
                    source: ExecutorSource::Project,
                    description: definition.description.clone(),
                    executor: definition.clone(),
                    default: false,
                },
            );
        }
        if let Some(legacy) = &project.executor {
            if project.executors.contains_key("legacy") {
                return Err(FactoryError::user(
                    "conflicting executor definitions: project defines both [executor] and [executors.legacy]",
                ));
            }
            legacy.validate_named("executor")?;
            aliases.insert(
                "legacy".to_string(),
                ResolvedExecutor {
                    alias: "legacy".to_string(),
                    source: ExecutorSource::Project,
                    description: legacy.description.clone(),
                    executor: legacy.clone(),
                    default: false,
                },
            );
        }

        let project_default = project.project.default_executor.as_deref();
        let global_default = machine.execution.default_executor.as_deref();
        for (label, value) in [
            ("project.default_executor", project_default),
            ("execution.default_executor", global_default),
        ] {
            if let Some(alias) = value {
                if alias.trim().is_empty() {
                    return Err(FactoryError::user(format!(
                        "{label} must not be empty"
                    )));
                }
            }
        }

        let default_alias = if let Some(alias) = project_default {
            Some(alias.to_string())
        } else if aliases.contains_key("legacy") {
            Some("legacy".to_string())
        } else {
            global_default.map(str::to_string)
        };
        for (alias, resolved) in aliases.iter_mut() {
            resolved.default = default_alias.as_deref() == Some(alias.as_str());
        }
        let catalog = Self {
            aliases,
            default_alias,
        };
        // Validate the effective Advisor section whenever executor aliases
        // are resolved, so invalid rounds or missing aliases fail clearly
        // before a task is accepted or executed.
        resolve_advisor(project, machine, &catalog)?;
        Ok(catalog)
    }

    /// Effective catalog for a registered project repository. An existing
    /// project configuration is loaded and validated; a missing one resolves
    /// to global definitions, matching discovery outside a project.
    pub fn for_repo(repo: &Path, machine: &MachineConfig) -> Result<Self> {
        let path = ProjectConfig::config_path(repo);
        if path.exists() {
            Self::new(&ProjectConfig::load(repo)?, machine)
        } else {
            Self::global(machine)
        }
    }

    /// Catalog of global executor aliases only, for discovery outside a
    /// registered project. Uses the same resolution and default selection as
    /// a project that defines no local executors or legacy section.
    pub fn global(machine: &MachineConfig) -> Result<Self> {
        let project = ProjectConfig {
            project: ProjectSection {
                name: String::new(),
                base_branch: default_base_branch(),
                default_executor: None,
            },
            executor: None,
            executors: BTreeMap::new(),
            validation: ValidationSection::default(),
            advisor: None,
            permissions: None,
            logging: LoggingSection::default(),
        };
        Self::new(&project, machine)
    }

    /// Resolve an explicit alias or the effective default selection.
    pub fn resolve(&self, explicit: Option<&str>) -> Result<ResolvedExecutor> {
        let alias = match explicit {
            Some(alias) => alias.to_string(),
            None => self.default_alias.clone().ok_or_else(|| {
                FactoryError::user(
                    "no executor selected: pass an executor alias or configure project.default_executor, [executor], or execution.default_executor",
                )
            })?,
        };
        self.aliases.get(&alias).cloned().ok_or_else(|| {
            let available = self.aliases.keys().cloned().collect::<Vec<_>>().join(", ");
            FactoryError::user(format!(
                "unknown executor alias '{alias}'; available executors: {}",
                if available.is_empty() { "none".to_string() } else { available }
            ))
        })
    }

    /// Resolve only the identifiable project legacy executor for a task
    /// persisted without an alias. Never substitutes the configured default.
    pub fn resolve_legacy(&self) -> Result<ResolvedExecutor> {
        self.aliases.get("legacy").cloned().ok_or_else(|| {
            FactoryError::user(
                "task has no recorded executor alias and the project defines no legacy [executor] or [executors.legacy] definition; refusing to substitute a default executor",
            )
        })
    }

    pub fn legacy(&self) -> Option<&ResolvedExecutor> {
        self.aliases.get("legacy")
    }

    pub fn default_alias(&self) -> Option<&str> {
        self.default_alias.as_deref()
    }

    pub fn aliases(&self) -> Vec<String> {
        self.aliases.keys().cloned().collect()
    }

    /// Discovery metadata for every effective alias in stable alias order.
    pub fn metadata(&self) -> Vec<ExecutorMetadata> {
        self.aliases
            .values()
            .map(ResolvedExecutor::metadata)
            .collect()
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

    /// Validate operation names with the configuration source in the error.
    pub fn validate_at(&self, source: &str, path: &Path) -> Result<()> {
        for op in &self.allow {
            if !KNOWN_OPERATIONS.contains(&op.as_str()) {
                return Err(FactoryError::InvalidConfig {
                    path: path.display().to_string(),
                    message: format!(
                        "{source}.permissions.allow contains unsupported operation '{op}'; supported operations: {}",
                        KNOWN_OPERATIONS.join(", ")
                    ),
                });
            }
        }
        Ok(())
    }
}

/// Resolve permissions without merging the two configuration levels.
///
/// An explicit project section replaces the whole global section. Without a
/// project section, global permissions apply; without either, execution is
/// denied for every operation.
pub fn resolve_permissions(
    project: Option<&PermissionSection>,
    global: Option<&PermissionSection>,
) -> PermissionSection {
    project
        .or(global)
        .cloned()
        .unwrap_or_else(|| PermissionSection { allow: Vec::new() })
}

/// Resolve and validate the permission snapshot shared by execution paths.
pub fn effective_permissions(
    project: Option<&PermissionSection>,
    project_path: &Path,
    global: Option<&PermissionSection>,
    global_path: &Path,
) -> Result<PermissionSection> {
    if let Some(permissions) = project {
        permissions.validate_at("project", project_path)?;
    }
    if let Some(permissions) = global {
        permissions.validate_at("global", global_path)?;
    }
    Ok(resolve_permissions(project, global))
}

/// Reject malformed permission lists before typed deserialization so the
/// diagnostic identifies the configuration source and offending value.
pub(crate) fn validate_permission_list_shape(
    document: &toml::Table,
    source: &str,
    path: &Path,
) -> Result<()> {
    let Some(toml::Value::Table(permissions)) = document.get("permissions") else {
        return Ok(());
    };
    let Some(allow) = permissions.get("allow") else {
        return Ok(());
    };
    match allow {
        toml::Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                if !matches!(value, toml::Value::String(_)) {
                    return Err(FactoryError::InvalidConfig {
                        path: path.display().to_string(),
                        message: format!(
                            "{source}.permissions.allow[{index}] must be an operation name string; found {value:?}"
                        ),
                    });
                }
            }
        }
        value => {
            return Err(FactoryError::InvalidConfig {
                path: path.display().to_string(),
                message: format!(
                    "{source}.permissions.allow must be an array of operation name strings; found {value:?}"
                ),
            });
        }
    }
    Ok(())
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
        let document: toml::Table = text.parse().map_err(|e: toml::de::Error| {
            FactoryError::InvalidConfig {
                path: path.display().to_string(),
                message: e.to_string(),
            }
        })?;
        validate_permission_list_shape(&document, "project", &path)?;
        let cfg: ProjectConfig = toml::from_str(&text).map_err(|e: toml::de::Error| {
            FactoryError::InvalidConfig {
                path: path.display().to_string(),
                message: e.to_string(),
            }
        })?;
        cfg.validate_at(&path)?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_at(Path::new("."))
    }

    pub fn validate_at(&self, path: &Path) -> Result<()> {
        if self.project.name.trim().is_empty() {
            return Err(FactoryError::user("project.name must not be empty"));
        }
        if let Some(default) = &self.project.default_executor {
            if default.trim().is_empty() {
                return Err(FactoryError::user(
                    "project.default_executor must not be empty",
                ));
            }
        }
        if let Some(executor) = &self.executor {
            executor.validate()?;
        }
        for (alias, executor) in &self.executors {
            if alias.trim().is_empty() {
                return Err(FactoryError::user("executor alias must not be empty"));
            }
            if alias == "legacy" && self.executor.is_some() {
                return Err(FactoryError::user(
                    "conflicting executor definitions: project defines both [executor] and [executors.legacy]",
                ));
            }
            executor.validate_named(&format!("executors.{alias}"))?;
        }
        if self.validation.timeout_seconds == 0 {
            return Err(FactoryError::user(
                "validation.timeout_seconds must be greater than 0",
            ));
        }
        if let Some(advisor) = &self.advisor {
            if advisor.max_rounds == Some(0) {
                return Err(FactoryError::user(
                    "advisor.max_rounds must be greater than 0",
                ));
            }
            if let Some(executor) = &advisor.executor {
                if executor.trim().is_empty() {
                    return Err(FactoryError::user(
                        "advisor.executor must not be empty",
                    ));
                }
            }
        }
        if let Some(permissions) = &self.permissions {
            permissions.validate_at("project", path)?;
        }
        Ok(())
    }

    /// Default configuration template written by `factory init`.
    pub fn template(name: &str) -> String {
        Self::template_with_permissions(name, true)
    }

    fn template_with_permissions(name: &str, include_permissions: bool) -> String {
        let permissions = if include_permissions {
            r#"
[permissions]
# Recognised operations: file_write, git_read, git_commit, network, subprocess.
# Operations outside this list fail execution without interactive prompting.
# Executors never modify Git metadata or history; Code Factory owns every
# commit regardless of this list, so git_commit grants no commit ability.
allow = ["file_write", "network"]
"#
        } else {
            ""
        };
        format!(
            r###"# Code Factory project configuration
# Documentation: docs/project-setup.md
#
# Machine-wide executors live in $FACTORY_HOME/config.toml (default:
# ~/.factory/config.toml) under [executors.<alias>] with an optional
# description, selected globally by [execution] default_executor. Select one
# for this project with [project] default_executor, or add project-local
# [executors.<alias>] definitions; a local alias replaces the whole matching
# global definition. Existing projects can still use the legacy [executor] section.

[project]
name = "{name}"
base_branch = "main"
default_executor = "local"

[executors.local]
# Optional human-readable description shown by `factory executors`.
# description = "Local executor"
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
# [executors.local.env]
# PATH_EXTRA = "/opt/homebrew/bin"

[executors.local.session]
mode = "persistent"
start_args = '--session-dir="$FACTORY_SESSION_DIR"'
resume_args = '--resume="$FACTORY_SESSION_PATH"'

[validation]
# Commands run independently by Factory after every attempt. Empty means
# validation is skipped. Recognised runner adapters: auto, generic, cargo,
# pytest, jest, vitest, gotest.
commands = []
timeout_seconds = 3600
{permissions}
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

    /// Template selected by `factory init`. When the machine configuration
    /// defines a usable global default executor, the project references it
    /// instead of duplicating its command; otherwise the self-contained local
    /// `[executors.local]` template is written so initialization works without any
    /// global executors.
    pub fn template_for(name: &str, machine: &MachineConfig) -> String {
        let include_permissions = machine.permissions.is_none();
        match machine.execution.default_executor.as_deref() {
            Some(alias) if machine.executors.contains_key(alias) => {
                Self::global_template(name, alias, include_permissions)
            }
            _ => Self::template_with_permissions(name, include_permissions),
        }
    }

    fn global_template(
        name: &str,
        default_executor: &str,
        include_permissions: bool,
    ) -> String {
        let alias = toml_basic_string(default_executor);
        let permissions = if include_permissions {
            r#"
[permissions]
# Recognised operations: file_write, git_read, git_commit, network, subprocess.
# Operations outside this list fail execution without interactive prompting.
# Executors never modify Git metadata or history; Code Factory owns every
# commit regardless of this list, so git_commit grants no commit ability.
allow = ["file_write", "network"]
"#
        } else {
            ""
        };
        format!(
            r###"# Code Factory project configuration
# Documentation: docs/project-setup.md
#
# This project uses the machine-wide default executor configured in
# $FACTORY_HOME/config.toml (default: ~/.factory/config.toml):
#   [execution]
#   default_executor = "..."
#   [executors.<alias>]
#   description = "Optional description shown by `factory executors`"
#   command = "..."
#
# Select another alias for this project with [project] default_executor below,
# or define project-local [executors.<alias>] definitions. A local alias
# replaces the whole matching global definition (command, timeout_seconds,
# max_attempts, env and session are not merged). Legacy [executor] sections
# remain supported.
#
# List effective executors with `factory executors --project {name}`.

[project]
name = "{name}"
base_branch = "main"
default_executor = {alias}

[validation]
# Commands run independently by Factory after every attempt. Empty means
# validation is skipped. Recognised runner adapters: auto, generic, cargo,
# pytest, jest, vitest, gotest.
commands = []
timeout_seconds = 3600
{permissions}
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


fn toml_basic_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other if other.is_control() => {
                out.push_str(&format!("\\u{:04X}", other as u32));
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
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
        assert!(config.executor.is_none());
        assert_eq!(config.project.default_executor.as_deref(), Some("local"));
        let executor = &config.executors["local"];
        assert_eq!(executor.timeout_seconds, 28_800);
        assert_eq!(executor.max_attempts, 10);
        assert_eq!(executor.session.mode, SessionMode::Persistent);
        assert_eq!(
            executor.session.resume_args(),
            r#"--resume="$FACTORY_SESSION_PATH""#
        );
        assert!(executor.command.starts_with("omp --print"));
        assert!(executor.command.contains("--no-extensions"));
        assert!(executor.command.contains("--no-lsp"));
        assert!(executor.command.contains("-e \"$HOME/.omp/jevstice\""));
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
                executor.command.contains(&format!("{tool},"))
                    || executor.command.contains(&format!("{tool}\n"))
                    || executor.command.contains(&format!("{tool} "))
                    || executor.command.ends_with(tool),
                "missing tool {tool} in {}",
                executor.command
            );
        }
        let (_, tools) = executor.command.split_once("--tools=").unwrap();
        for forbidden in ["bash", "shell", "eval", "python", "task", "subagent"] {
            assert!(
                !tools.trim().split(',').any(|name| name == forbidden),
                "unexpected tool {forbidden}"
            );
        }
        assert!(config.validation.commands.is_empty());
        assert_eq!(config.validation.timeout_seconds, 3_600);
        assert_eq!(
            config.permissions.as_ref().unwrap().allow,
            vec!["file_write".to_string(), "network".to_string()]
        );
        assert_eq!(config.logging.format, LoggingFormat::OmpJson);
        assert!(config.logging.thoughts);
        assert!(config.logging.tools);
        assert!(config.logging.tool_results);
        assert!(config.logging.validation);
        assert!(executor.command.contains("--mode=json"));
    }

    #[test]
    fn init_template_uses_defined_global_default_without_duplicating_command() {
        let machine: MachineConfig = toml::from_str(
            r#"
[execution]
default_executor = "smart"
[executors.smart]
description = "Smart global"
command = "smart-global-command-marker"
timeout_seconds = 99
"#,
        )
        .unwrap();
        machine.validate(Path::new("machine.toml")).unwrap();
        let template = ProjectConfig::template_for("demo", &machine);
        assert!(!template.contains("smart-global-command-marker"));
        assert!(template.contains("[executors.<alias>]"));
        assert!(template.contains("$FACTORY_HOME/config.toml"));
        assert!(template.contains("~/.factory/config.toml"));
        assert!(template.contains("whole matching global"));
        let config: ProjectConfig = toml::from_str(&template).unwrap();
        config.validate().unwrap();
        assert_eq!(config.project.default_executor.as_deref(), Some("smart"));
        assert!(config.executor.is_none());
        assert!(config.executors.is_empty());
    }

    #[test]
    fn init_template_falls_back_to_local_without_usable_global_default() {
        let no_executors = MachineConfig::default();
        assert_eq!(
            ProjectConfig::template_for("demo", &no_executors),
            ProjectConfig::template("demo")
        );

        let executors_without_default: MachineConfig = toml::from_str(
            r#"
[executors.alpha]
command = "alpha-cmd"
"#,
        )
        .unwrap();
        assert_eq!(
            ProjectConfig::template_for("demo", &executors_without_default),
            ProjectConfig::template("demo")
        );

        let unknown_default: MachineConfig = toml::from_str(
            r#"
[execution]
default_executor = "missing"
[executors.alpha]
command = "alpha-cmd"
"#,
        )
        .unwrap();
        let template = ProjectConfig::template_for("demo", &unknown_default);
        assert_eq!(template, ProjectConfig::template("demo"));
        let config: ProjectConfig = toml::from_str(&template).unwrap();
        config.validate().unwrap();
        assert!(config.executor.is_none());
        assert_eq!(config.project.default_executor.as_deref(), Some("local"));
        assert!(config.executors.contains_key("local"));
    }

    #[test]
    fn global_catalog_lists_global_aliases_and_marks_only_global_default() {
        let machine: MachineConfig = toml::from_str(
            r#"
[execution]
default_executor = "smart"
[executors.smart]
description = "Smart"
command = "smart-cmd"
timeout_seconds = 12
max_attempts = 2
[executors.other]
command = "other-cmd"
"#,
        )
        .unwrap();
        machine.validate(Path::new("machine.toml")).unwrap();
        let catalog = ExecutorCatalog::global(&machine).unwrap();
        assert_eq!(catalog.default_alias(), Some("smart"));
        let metadata = catalog.metadata();
        assert_eq!(metadata.len(), 2);
        let smart = metadata.iter().find(|m| m.alias == "smart").unwrap();
        assert_eq!(smart.source, ExecutorSource::Global);
        assert!(smart.default);
        assert_eq!(smart.timeout_seconds, 12);
        assert_eq!(smart.max_attempts, 2);
        assert_eq!(smart.description.as_deref(), Some("Smart"));
        let other = metadata.iter().find(|m| m.alias == "other").unwrap();
        assert!(!other.default);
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
        let executor = config.executor.as_ref().unwrap();
        assert_eq!(executor.timeout_seconds, 28_800);
        assert_eq!(executor.max_attempts, 10);
        assert_eq!(executor.session.mode, SessionMode::Stateless);
        assert_eq!(config.validation.timeout_seconds, 3_600);
        assert_eq!(config.validation.runner, ValidationRunner::Auto);
        assert!(config.permissions.is_none());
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
        let executor = config.executor.as_ref().unwrap();
        assert_eq!(executor.command, "my-coding-agent --non-interactive");
        assert!(!executor.session.is_persistent());
    }

    fn parse_configs(project_text: &str, machine_text: &str) -> (ProjectConfig, MachineConfig) {
        let project: ProjectConfig = toml::from_str(project_text).unwrap();
        project.validate().unwrap();
        let machine: MachineConfig = toml::from_str(machine_text).unwrap();
        machine.validate(Path::new("machine.toml")).unwrap();
        (project, machine)
    }

    #[test]
    fn precedence_covers_explicit_project_default_legacy_global_default() {
        let machine_text = r#"
[execution]
default_executor = "global"

[executors.global]
command = "global-cmd"
[executors.shared]
description = "Shared global"
command = "global-shared"
timeout_seconds = 11
max_attempts = 2
env = { GLOBAL_ONLY = "1" }
[executors.shared.session]
mode = "persistent"
start_args = "--start"
"#;
        let legacy_project = r#"
[project]
name = "p"
[executor]
command = "legacy-cmd"
"#;
        let (project, machine) = parse_configs(legacy_project, machine_text);
        let catalog = ExecutorCatalog::new(&project, &machine).unwrap();
        assert_eq!(catalog.resolve(None).unwrap().alias, "legacy");
        assert_eq!(catalog.resolve(Some("shared")).unwrap().alias, "shared");
        assert_eq!(catalog.default_alias(), Some("legacy"));
        let metadata = catalog.metadata();
        let by_alias = |alias: &str| {
            metadata
                .iter()
                .find(|m| m.alias == alias)
                .unwrap_or_else(|| panic!("missing alias {alias}"))
        };
        assert!(by_alias("legacy").default);
        assert_eq!(by_alias("legacy").source, ExecutorSource::Project);
        assert!(!by_alias("global").default);
        assert_eq!(by_alias("global").source, ExecutorSource::Global);
        assert_eq!(by_alias("global").timeout_seconds, 28_800);
        assert_eq!(by_alias("global").max_attempts, 10);
        assert_eq!(by_alias("shared").description.as_deref(), Some("Shared global"));
        assert_eq!(by_alias("shared").timeout_seconds, 11);
        assert_eq!(by_alias("shared").max_attempts, 2);

        let (project, machine) = parse_configs(
            r#"
[project]
name = "p"
default_executor = "local"
[executor]
command = "legacy-cmd"
[executors.local]
description = "Local executor"
command = "local-cmd"
"#,
            machine_text,
        );
        let catalog = ExecutorCatalog::new(&project, &machine).unwrap();
        let resolved = catalog.resolve(None).unwrap();
        assert_eq!(resolved.alias, "local");
        assert!(resolved.default);
        assert_eq!(resolved.source, ExecutorSource::Project);
        assert_eq!(resolved.description.as_deref(), Some("Local executor"));
        assert_eq!(catalog.resolve(Some("global")).unwrap().alias, "global");
        assert_eq!(catalog.resolve(Some("legacy")).unwrap().alias, "legacy");

        let (project, machine) = parse_configs(
            r#"
[project]
name = "p"
"#,
            r#"
[execution]
default_executor = "alpha"
[executors.alpha]
command = "alpha-cmd"
"#,
        );
        let catalog = ExecutorCatalog::new(&project, &machine).unwrap();
        let resolved = catalog.resolve(None).unwrap();
        assert_eq!(resolved.alias, "alpha");
        assert_eq!(resolved.source, ExecutorSource::Global);
    }

    #[test]
    fn unknown_selected_aliases_never_fall_through_and_explicit_works_without_default() {
        let (project, machine) = parse_configs(
            r#"
[project]
name = "p"
default_executor = "missing"
[executor]
command = "legacy-cmd"
"#,
            r#"
[execution]
default_executor = "global"
[executors.global]
command = "global-cmd"
"#,
        );
        let catalog = ExecutorCatalog::new(&project, &machine).unwrap();
        let err = catalog.resolve(None).unwrap_err().to_string();
        assert!(err.contains("unknown executor alias 'missing'"), "{err}");
        assert!(!catalog.metadata().iter().any(|m| m.default));
        assert_eq!(catalog.resolve(Some("global")).unwrap().alias, "global");
        assert_eq!(catalog.resolve(Some("legacy")).unwrap().alias, "legacy");

        let (project, machine) = parse_configs(
            r#"
[project]
name = "p"
[executors.alpha]
command = "alpha-cmd"
[executors.beta]
command = "beta-cmd"
"#,
            "",
        );
        let catalog = ExecutorCatalog::new(&project, &machine).unwrap();
        assert!(catalog.resolve(None).is_err());
        assert_eq!(catalog.resolve(Some("beta")).unwrap().alias, "beta");
        let err = catalog.resolve(Some("missing")).unwrap_err().to_string();
        assert!(err.contains("unknown executor alias 'missing'"), "{err}");
        assert!(!err.contains("beta-cmd"));
    }

    #[test]
    fn project_alias_replaces_whole_global_definition_with_ordinary_defaults() {
        let machine_text = r#"
[executors.shared]
description = "Global shared"
command = "global-cmd"
timeout_seconds = 5
max_attempts = 3
env = { GLOBAL_ONLY = "1", SHARED = "global" }
[executors.shared.session]
mode = "persistent"
start_args = "--global-start"
resume_args = "--global-resume"
[executors.other]
description = "Other global"
command = "other-cmd"
"#;
        let (project, machine) = parse_configs(
            r#"
[project]
name = "p"
[executors.shared]
description = "Project shared"
command = "project-cmd"
"#,
            machine_text,
        );
        let catalog = ExecutorCatalog::new(&project, &machine).unwrap();
        let resolved = catalog.resolve(Some("shared")).unwrap();
        assert_eq!(resolved.source, ExecutorSource::Project);
        assert_eq!(resolved.description.as_deref(), Some("Project shared"));
        assert_eq!(resolved.executor.command, "project-cmd");
        assert_eq!(resolved.executor.timeout_seconds, 28_800);
        assert_eq!(resolved.executor.max_attempts, 10);
        assert!(resolved.executor.env.is_empty());
        assert!(!resolved.executor.session.is_persistent());
        assert!(resolved.executor.session.start_args.is_none());
        assert!(resolved.executor.session.resume_args.is_none());

        let other = catalog.resolve(Some("other")).unwrap();
        assert_eq!(other.source, ExecutorSource::Global);
        assert_eq!(other.description.as_deref(), Some("Other global"));
        assert_eq!(other.executor.command, "other-cmd");
    }

    #[test]
    fn legacy_alias_is_reserved_and_conflicting_project_definitions_are_rejected() {
        let machine: MachineConfig = toml::from_str(
            r#"
[executors.legacy]
command = "global-legacy"
"#,
        )
        .unwrap();
        let err = machine
            .validate(Path::new("machine.toml"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("legacy"), "{err}");
        assert!(err.contains("reserved"), "{err}");

        let conflict: ProjectConfig = toml::from_str(
            r#"
[project]
name = "p"
[executor]
command = "legacy-cmd"
[executors.legacy]
command = "converted-cmd"
"#,
        )
        .unwrap();
        let err = conflict.validate().unwrap_err().to_string();
        assert!(err.contains("conflicting executor definitions"), "{err}");
        let machine = MachineConfig::default();
        assert!(ExecutorCatalog::new(&conflict, &machine).is_err());

        let (project, _) = parse_configs(
            r#"
[project]
name = "p"
[executors.legacy]
description = "Converted legacy"
command = "converted-cmd"
"#,
            "",
        );
        let catalog = ExecutorCatalog::new(&project, &MachineConfig::default()).unwrap();
        let legacy = catalog.resolve(None).unwrap();
        assert_eq!(legacy.alias, "legacy");
        assert_eq!(legacy.source, ExecutorSource::Project);
        assert!(legacy.default);
        assert_eq!(legacy.description.as_deref(), Some("Converted legacy"));
        assert_eq!(legacy.executor.command, "converted-cmd");
    }

    #[test]
    fn old_project_resolves_legacy_with_missing_global_config_and_global_only_projects_work() {
        let legacy_project: ProjectConfig = toml::from_str(
            r#"
[project]
name = "old"
[executor]
command = "old-agent"
"#,
        )
        .unwrap();
        legacy_project.validate().unwrap();
        let catalog = ExecutorCatalog::new(&legacy_project, &MachineConfig::default()).unwrap();
        let resolved = catalog.resolve(None).unwrap();
        assert_eq!(resolved.alias, "legacy");
        assert_eq!(resolved.source, ExecutorSource::Project);
        assert!(resolved.default);
        assert_eq!(resolved.executor.command, "old-agent");

        let global_only: ProjectConfig = toml::from_str(
            r#"
[project]
name = "new"
"#,
        )
        .unwrap();
        global_only.validate().unwrap();
        let machine: MachineConfig = toml::from_str(
            r#"
[execution]
default_executor = "deepseek"
[executors.deepseek]
description = "DeepSeek"
command = "deepseek-agent"
timeout_seconds = 120
max_attempts = 4
"#,
        )
        .unwrap();
        machine.validate(Path::new("machine.toml")).unwrap();
        let catalog = ExecutorCatalog::new(&global_only, &machine).unwrap();
        let resolved = catalog.resolve(None).unwrap();
        assert_eq!(resolved.alias, "deepseek");
        assert_eq!(resolved.source, ExecutorSource::Global);
        assert_eq!(resolved.description.as_deref(), Some("DeepSeek"));
        assert_eq!(resolved.executor.timeout_seconds, 120);
        assert_eq!(resolved.executor.max_attempts, 4);
        assert!(resolved.executor.session.mode == SessionMode::Stateless);
    }

    #[test]
    fn permission_sections_preserve_omitted_empty_and_legacy_default_distinctions() {
        let project: ProjectConfig = toml::from_str(
            r#"
[project]
name = "p"
[permissions]
allow = []
"#,
        )
        .unwrap();
        assert_eq!(project.permissions.as_ref().unwrap().allow, Vec::<String>::new());
        let serialized = toml::to_string(&project).unwrap();
        let reparsed: ProjectConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(reparsed.permissions, project.permissions);

        let legacy: ProjectConfig = toml::from_str(
            r#"
[project]
name = "p"
[permissions]
"#,
        )
        .unwrap();
        assert_eq!(
            legacy.permissions.as_ref().unwrap().allow,
            vec!["file_write".to_string(), "network".to_string()]
        );
        let omitted: ProjectConfig = toml::from_str(
            r#"
[project]
name = "p"
"#,
        )
        .unwrap();
        assert!(omitted.permissions.is_none());
        assert!(!toml::to_string(&omitted).unwrap().contains("[permissions]"));
    }

    #[test]
    fn permission_precedence_covers_all_section_presence_combinations() {
        let global = PermissionSection {
            allow: vec!["file_write".into(), "network".into()],
        };
        let global_file_write = PermissionSection {
            allow: vec!["file_write".into()],
        };
        let global_empty = PermissionSection { allow: Vec::new() };
        let project = PermissionSection {
            allow: vec!["file_write".into()],
        };
        let project_additional = PermissionSection {
            allow: vec!["network".into(), "subprocess".into()],
        };
        let project_network = PermissionSection {
            allow: vec!["network".into()],
        };
        let empty = PermissionSection { allow: Vec::new() };
        let cases: [(
            Option<&PermissionSection>,
            Option<&PermissionSection>,
            Vec<String>,
        ); 9] = [
            // global file_write, network | project omitted | inherit both
            (None, Some(&global), vec!["file_write".into(), "network".into()]),
            // global file_write, network | project file_write | replace
            (Some(&project), Some(&global), vec!["file_write".into()]),
            // global file_write | project network, subprocess | additional grants
            (Some(&project_additional), Some(&global_file_write), vec!["network".into(), "subprocess".into()]),
            // global file_write, network | project [] | deny all
            (Some(&empty), Some(&global), Vec::new()),
            // global [] | project network | project still replaces
            (Some(&project_network), Some(&global_empty), vec!["network".into()]),
            // global [] | project omitted | deny all
            (None, Some(&global_empty), Vec::new()),
            // global omitted | project network | project applies
            (Some(&project_network), None, vec!["network".into()]),
            // global omitted | project [] | deny all
            (Some(&empty), None, Vec::new()),
            // both omitted | deny all
            (None, None, Vec::new()),
        ];
        for (project_section, global_section, expected) in cases {
            let effective = effective_permissions(
                project_section,
                Path::new("project.toml"),
                global_section,
                Path::new("machine.toml"),
            )
            .unwrap();
            assert_eq!(effective.allow, expected);
        }
    }

    #[test]
    fn project_loader_reports_malformed_permission_lists_with_source_and_value() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let path = ProjectConfig::config_path(&repo);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for (text, marker) in [
            ("[project]\nname = \"p\"\n[permissions]\nallow = \"file_write\"\n", "file_write"),
            ("[project]\nname = \"p\"\n[permissions]\nallow = [1]\n", "allow[0]"),
        ] {
            std::fs::write(&path, text).unwrap();
            let error = ProjectConfig::load(&repo).unwrap_err().to_string();
            assert!(error.contains(&path.display().to_string()), "{error}");
            assert!(error.contains("project.permissions.allow"), "{error}");
            assert!(error.contains(marker), "{error}");
        }
    }

    #[test]
    fn permission_validation_identifies_each_source_and_path() {
        let invalid = PermissionSection {
            allow: vec!["not_an_operation".into()],
        };
        let project_error = invalid
            .validate_at("project", Path::new("repo/.factory/config.toml"))
            .unwrap_err()
            .to_string();
        assert!(project_error.contains("project.permissions.allow"), "{project_error}");
        assert!(project_error.contains("repo/.factory/config.toml"), "{project_error}");
        assert!(project_error.contains("not_an_operation"), "{project_error}");

        let global_error = invalid
            .validate_at("global", Path::new("home/config.toml"))
            .unwrap_err()
            .to_string();
        assert!(global_error.contains("global.permissions.allow"), "{global_error}");
        assert!(global_error.contains("home/config.toml"), "{global_error}");
        assert!(global_error.contains("not_an_operation"), "{global_error}");
    }

    #[test]
    fn any_present_global_permissions_suppress_local_template_on_both_paths() {
        for global_permissions in [
            "[permissions]\nallow = [\"file_write\", \"network\"]\n",
            "[permissions]\nallow = []\n",
            "[permissions]\n",
        ] {
            for global_default in [false, true] {
                let machine: MachineConfig = toml::from_str(&format!(
                    r#"
{global_permissions}
{}
"#,
                    if global_default {
                        "[execution]\ndefault_executor = \"shared\"\n[executors.shared]\ncommand = \"shared-agent\"\n"
                    } else {
                        ""
                    }
                ))
                .unwrap();
                let template = ProjectConfig::template_for("demo", &machine);
                assert!(!template.contains("[permissions]"), "{template}");
                let parsed: ProjectConfig = toml::from_str(&template).unwrap();
                assert!(parsed.permissions.is_none());
                assert_eq!(parsed.project.default_executor.as_deref(), if global_default { Some("shared") } else { Some("local") });
            }
        }

        let absent = ProjectConfig::template_for("demo", &MachineConfig::default());
        assert!(absent.contains("[permissions]"));
        assert!(absent.contains("allow = [\"file_write\", \"network\"]"));
    }
}
