use std::ffi::OsString;
use std::path::Path;

use crate::config::PermissionSection;
use crate::error::{FactoryError, Result};
use super::{
    denied_read_paths, protected_write_paths, sandbox_env_enabled, SandboxLaunch, SandboxPolicy,
};

/// Build the seatbelt sandbox profile enforcing permitted operations.
///
/// Everything is allowed by default; the profile denies what the project
/// configuration does not permit, so unsupported operations fail immediately
/// with "Operation not permitted" instead of prompting.
pub fn sandbox_profile(
    permissions: &PermissionSection,
    worktree: &Path,
) -> String {
    build_profile(permissions, worktree, None)
}

/// Build a read-only profile for an Advisor invocation: all writes are
/// denied except an isolated scratch directory outside the candidate and
/// original checkout. Network/subprocess policy is preserved from the
/// effective execution permissions so credential-controlled agents can run.
pub fn read_only_sandbox_profile(
    permissions: &PermissionSection,
    worktree: &Path,
    scratch: &Path,
) -> String {
    build_profile(permissions, worktree, Some(scratch))
}

fn build_profile(
    permissions: &PermissionSection,
    worktree: &Path,
    read_only_scratch: Option<&Path>,
) -> String {
    let mut policy = SandboxPolicy::from_permissions(permissions);
    if read_only_scratch.is_some() {
        policy.file_write = false;
    }
    let mut lines = vec!["(version 1)".to_string(), "(allow default)".to_string()];
    if !policy.network {
        lines.push("(deny network*)".to_string());
    }
    if !policy.subprocess {
        // sandbox-exec and the shell must exec in place to start the agent.
        // Block new processes instead; exec retains the sandbox.
        lines.push("(deny process-fork)".to_string());
    }
    for path in denied_read_paths() {
        let escaped = sbpl_escape(&path.to_string_lossy());
        lines.push(format!("(deny file-read* (subpath \"{escaped}\"))"));
    }
    if !policy.file_write {
        lines.push("(deny file-write*)".to_string());
    }
    if let Some(scratch) = read_only_scratch {
        // Later rules override earlier ones in SBPL; allow writes only below
        // the isolated Factory-owned scratch directory (and its canonical
        // path so /private/tmp and /tmp symlinks cannot bypass the exception).
        let mut candidates = vec![scratch.to_path_buf()];
        if let Ok(canonical) = scratch.canonicalize() {
            if !candidates.contains(&canonical) {
                candidates.push(canonical);
            }
        }
        for path in candidates {
            let escaped = sbpl_escape(&path.to_string_lossy());
            lines.push(format!("(allow file-write* (literal \"{escaped}\"))"));
            lines.push(format!("(allow file-write* (subpath \"{escaped}\"))"));
        }
        // Standard sink used by shells and agents; contains no state.
        lines.push("(allow file-write* (literal \"/dev/null\"))".to_string());
    }
    // Git metadata is always read-only for executors, regardless of the
    // configured permissions or command filtering. Protect the worktree
    // `.git` indirection, the worktree-specific Git directory and the
    // shared repository Git directory (refs, objects, config, hooks).
    // Factory configuration is never writable by executors either.
    for path in protected_write_paths(worktree) {
        let escaped = sbpl_escape(&path.to_string_lossy());
        lines.push(format!("(deny file-write* (literal \"{escaped}\"))"));
        lines.push(format!("(deny file-write* (subpath \"{escaped}\"))"));
    }
    lines.join("\n")
}

fn sbpl_escape(path: &str) -> String {
    path.replace('\\', "\\\\").replace('"', "\\\"")
}

pub fn unavailable_message() -> String {
    "restricted execution requires OS sandbox enforcement, but /usr/bin/sandbox-exec is unavailable or FACTORY_SANDBOX=0"
        .to_string()
}

pub fn prepare(
    permissions: &PermissionSection,
    worktree: &Path,
    command: &str,
    skip_check: bool,
) -> Result<SandboxLaunch> {
    prepare_profile(permissions, worktree, command, skip_check, None)
}

/// Prepare a read-only Advisor launch with a writable isolated scratch
/// directory. Fails closed when sandbox enforcement is unavailable.
pub fn prepare_read_only(
    permissions: &PermissionSection,
    worktree: &Path,
    scratch: &Path,
    command: &str,
    skip_check: bool,
) -> Result<SandboxLaunch> {
    std::fs::create_dir_all(scratch).map_err(|e| FactoryError::SandboxUnavailable {
        message: format!(
            "cannot create isolated advisor scratch directory {}: {e}",
            scratch.display()
        ),
    })?;
    prepare_profile(permissions, worktree, command, skip_check, Some(scratch))
}

fn prepare_profile(
    permissions: &PermissionSection,
    worktree: &Path,
    command: &str,
    skip_check: bool,
    scratch: Option<&Path>,
) -> Result<SandboxLaunch> {
    if !sandbox_env_enabled() {
        return Err(FactoryError::SandboxUnavailable {
            message: unavailable_message(),
        });
    }
    if !skip_check && !Path::new("/usr/bin/sandbox-exec").exists() {
        return Err(FactoryError::SandboxUnavailable {
            message: unavailable_message(),
        });
    }
    let profile = build_profile(permissions, worktree, scratch);
    let script = format!(
        "exec /usr/bin/sandbox-exec -p {} /bin/sh -c {}",
        crate::executor::shell_quote(&profile),
        crate::executor::shell_quote(command)
    );
    Ok(SandboxLaunch::new(
        "/bin/sh",
        vec![OsString::from("-c"), OsString::from(script)],
    ))
}
