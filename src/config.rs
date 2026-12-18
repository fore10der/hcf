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
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
    /// Extra environment variables for the executor (values are names or
    /// literal values; no plaintext API credentials are stored by default).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

fn default_timeout() -> u64 {
    3600
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidationSection {
    #[serde(default)]
    pub commands: Vec<String>,
}

/// Permitted operations for the executor.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionSection {
    /// Operations the executor may perform. Unsupported operations fail
    /// without waiting for interactive authorization.
    #[serde(default = "default_allowed_ops")]
    pub allow: Vec<String>,
}

fn default_allowed_ops() -> Vec<String> {
    vec!["file_write".to_string(), "git_read".to_string()]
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
# Command run unattended inside the task worktree. It receives the full
# implementation specification on stdin and via $FACTORY_SPEC_PATH.
command = "claude -p --dangerously-skip-permissions"
timeout_seconds = 3600
# Credentials are read from the environment, never stored here in plaintext.
# [executor.env]
# PATH_EXTRA = "/opt/homebrew/bin"

[validation]
commands = [
    "npm run typecheck",
    "npm test",
]

[permissions]
# Recognised operations: file_write, git_read, git_commit, network, subprocess.
# Operations outside this list fail execution without interactive prompting.
# Executors never modify Git metadata or history; Code Factory owns every
# commit regardless of this list, so git_commit grants no commit ability.
allow = ["file_write", "git_read"]
"###
        )
    }
}
