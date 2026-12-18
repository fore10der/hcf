use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;

use crate::config::{ProjectConfig, KNOWN_OPERATIONS};
use crate::error::{FactoryError, Result};

/// Outcome of one executor run.
#[derive(Debug, Clone)]
pub struct ExecutionOutcome {
    /// Process exited with code 0.
    pub success: bool,
    /// Timed out and was terminated.
    pub timed_out: bool,
    /// Output indicates a sandbox/permission denial (R29).
    pub permission_denied: bool,
    /// Exit code when available.
    pub exit_code: Option<i32>,
    /// Captured combined output (tail).
    pub output: String,
}

/// Request handed to an executor implementation.
#[derive(Debug, Clone)]
pub struct ExecutionRequest {
    pub task_id: String,
    pub worktree: PathBuf,
    pub specification: String,
    /// File holding the full specification (beside the worktree, never
    /// inside it so it cannot pollute the implementation diff).
    pub spec_path: PathBuf,
    pub config: ProjectConfig,
}

/// Replaceable executor integration (R3, A3).
///
/// The orchestrator depends only on this trait; the concrete coding-agent
/// invocation can be swapped without touching task lifecycle.
#[async_trait]
pub trait Executor: Send + Sync {
    async fn execute(&self, req: ExecutionRequest) -> Result<ExecutionOutcome>;
}

/// Default executor: run the project-configured command as an unattended
/// subprocess inside the dedicated worktree (R28).
pub struct CommandExecutor;

/// Build the seatbelt sandbox profile enforcing permitted operations (R29).
///
/// Everything is allowed by default; the profile denies what the project
/// configuration does not permit, so unsupported operations fail immediately
/// with "Operation not permitted" instead of prompting.
pub fn sandbox_profile(config: &ProjectConfig, worktree: &std::path::Path) -> String {
    let mut lines = vec!["(version 1)".to_string(), "(allow default)".to_string()];
    if !config.permissions.is_allowed("network") {
        lines.push("(deny network*)".to_string());
    }
    if !config.permissions.is_allowed("subprocess") {
        // sandbox-exec and the shell must exec in place to start the agent.
        // Block new processes instead; exec retains the sandbox.
        lines.push("(deny process-fork)".to_string());
    }
    if let Ok(home) = std::env::var("HOME") {
        for cred in [".ssh", ".aws", ".gnupg", ".netrc"] {
            lines.push(format!("(deny file-read* (subpath \"{home}/{cred}\"))"));
        }
    }
    if !config.permissions.is_allowed("file_write") {
        lines.push(format!(
            "(deny file-write* (subpath \"{}\"))",
            worktree.display()
        ));
    }
    lines.join("\n")
}

fn sandbox_available() -> bool {
    std::env::var("FACTORY_SANDBOX")
        .map(|v| v != "0")
        .unwrap_or(true)
        && std::path::Path::new("/usr/bin/sandbox-exec").exists()
}

#[async_trait]
impl Executor for CommandExecutor {
    async fn execute(&self, req: ExecutionRequest) -> Result<ExecutionOutcome> {
        let ExecutionRequest {
            task_id,
            worktree,
            specification,
            spec_path,
            config,
        } = req;

        // Unknown operation names never reach the sandbox: fail fast.
        for op in &config.permissions.allow {
            if !KNOWN_OPERATIONS.contains(&op.as_str()) {
                return Err(FactoryError::UnsupportedOperation {
                    name: op.clone(),
                    supported: KNOWN_OPERATIONS.iter().map(|s| s.to_string()).collect(),
                });
            }
        }

        let profile = sandbox_profile(&config, &worktree);
        let mut cmd = tokio::process::Command::new("/bin/sh");
        if sandbox_available() {
            cmd.arg("-c").arg(format!(
                "exec /usr/bin/sandbox-exec -p {} /bin/sh -c {}",
                shell_quote(&profile),
                shell_quote(&config.executor.command)
            ));
        } else {
            cmd.arg("-c").arg(&config.executor.command);
        }
        cmd.current_dir(&worktree)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Own process group so a timeout can kill the whole tree (R30).
            .process_group(0)
            .env("FACTORY_TASK_ID", &task_id)
            .env("FACTORY_SPEC_PATH", &spec_path)
            .env("FACTORY_WORKTREE", &worktree)
            .env("FACTORY_PROJECT_NAME", &config.project.name)
            .env("FACTORY_BASE_BRANCH", &config.project.base_branch)
            // Unattended: executors must not prompt (R28).
            .env("CI", "1");
        // Applicable project environment (R28): ambient environment plus
        // configured additions; credentials stay ambient, never in config.
        for (k, v) in &config.executor.env {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().map_err(|e| FactoryError::ExecutorStartup {
            command: config.executor.command.clone(),
            message: e.to_string(),
        })?;

        // Feed the full specification on stdin, then close it.
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let spec = specification.clone();
            tokio::spawn(async move {
                let _ = stdin.write_all(spec.as_bytes()).await;
                let _ = stdin.shutdown().await;
            });
        }

        let timeout = Duration::from_secs(config.executor.timeout_seconds.max(1));
        let pid = child.id();
        match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Err(_elapsed) => {
                // Terminate stalled executor and its children (R30).
                if let Some(pid) = pid {
                    unsafe {
                        ::libc::kill(-(pid as i32), ::libc::SIGKILL);
                    }
                }
                Ok(ExecutionOutcome {
                    success: false,
                    timed_out: true,
                    permission_denied: false,
                    exit_code: None,
                    output: format!(
                        "executor timed out after {}s; process group terminated",
                        config.executor.timeout_seconds
                    ),
                })
            }
            Ok(Err(e)) => Err(FactoryError::user(format!(
                "executor execution failed: {e}"
            ))),
            Ok(Ok(out)) => {
                let mut text = String::from_utf8_lossy(&out.stdout).to_string();
                let err = String::from_utf8_lossy(&out.stderr).to_string();
                if !err.is_empty() {
                    if !text.is_empty() && !text.ends_with('\n') {
                        text.push('\n');
                    }
                    text.push_str(&err);
                }
                Ok(ExecutionOutcome {
                    success: out.status.success(),
                    timed_out: false,
                    permission_denied: is_permission_denied(&text),
                    exit_code: out.status.code(),
                    output: tail(&text, 8000),
                })
            }
        }
    }
}

/// Detect sandbox/permission denials so the task fails without waiting for
/// interactive authorization (R29).
fn is_permission_denied(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("operation not permitted")
        || lower.contains("sandbox-exec:")
        || lower.contains("(deny")
        || lower.contains("permission denied")
}

/// Single-quote a string for POSIX shells.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn tail(text: &str, max: usize) -> String {
    if text.len() <= max {
        text.to_string()
    } else {
        let mut start = text.len() - max;
        while start < text.len() && !text.is_char_boundary(start) {
            start += 1;
        }
        format!("…{}", &text[start..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_denies_unlisted() {
        let mut config = crate::config::ProjectConfig {
            project: crate::config::ProjectSection {
                name: "p".into(),
                base_branch: "main".into(),
            },
            executor: crate::config::ExecutorSection {
                command: "true".into(),
                timeout_seconds: 5,
                env: Default::default(),
            },
            validation: Default::default(),
            permissions: crate::config::PermissionSection {
                allow: vec!["file_write".into()],
            },
        };
        let p = sandbox_profile(&config, std::path::Path::new("/wt"));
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
        assert!(!p.contains("(deny file-write* (subpath \"/wt\"))"));
        config.permissions.allow.push("network".into());
        config.permissions.allow.push("subprocess".into());
        let p = sandbox_profile(&config, std::path::Path::new("/wt"));
        assert!(!p.contains("(deny network*)"));
        assert!(!p.contains("(deny process-fork)"));
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("a'b"), r"'a'\''b'");
    }
}
