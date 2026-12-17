use std::path::Path;
use std::process::Stdio;

use serde::Serialize;

use crate::error::Result;

/// Result of one configured validation command (R31).
#[derive(Debug, Clone, Serialize)]
pub struct ValidationResult {
    pub command: String,
    pub exit_code: Option<i32>,
    pub passed: bool,
    /// Truncated combined output for failure diagnosis.
    pub output_tail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ValidationReport {
    pub results: Vec<ValidationResult>,
    pub passed: bool,
}

/// Independently execute the project's configured validation commands inside
/// the execution worktree (R31). Never trusts executor-reported results.
pub async fn run_validation(
    worktree: &Path,
    commands: &[String],
) -> Result<ValidationReport> {
    let mut results = Vec::new();
    let mut passed = true;
    for command in commands {
        let out = tokio::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .current_dir(worktree)
            .stdin(Stdio::null())
            .output()
            .await?;
        let mut text = String::from_utf8_lossy(&out.stdout).to_string();
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        if !err.is_empty() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&err);
        }
        let ok = out.status.success();
        passed &= ok;
        results.push(ValidationResult {
            command: command.clone(),
            exit_code: out.status.code(),
            passed: ok,
            output_tail: tail(&text, 4000),
        });
    }
    Ok(ValidationReport { results, passed })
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
