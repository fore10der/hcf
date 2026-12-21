use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use crate::config::{ValidationRunner, ValidationSection};
use crate::error::{FactoryError, Result};
use crate::log_event::LogKind;
use crate::log_reporter::LogReporter;

/// Reliable validation verdict, separate from the human-readable report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum ValidationVerdict {
    Pass,
    Fail,
    Error,
}

impl ValidationVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            ValidationVerdict::Pass => "PASS",
            ValidationVerdict::Fail => "FAIL",
            ValidationVerdict::Error => "ERROR",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "PASS" | "pass" => Some(ValidationVerdict::Pass),
            "FAIL" | "fail" => Some(ValidationVerdict::Fail),
            "ERROR" | "error" => Some(ValidationVerdict::Error),
            _ => None,
        }
    }
}

/// Structured failure details for repair feedback.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FailureReport {
    pub failed_commands: Vec<String>,
    pub failed_tests: Vec<String>,
    pub expected: Vec<String>,
    pub actual: Vec<String>,
    pub diagnostics: String,
}

/// Result of one configured validation command.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidationResult {
    pub command: String,
    pub exit_code: Option<i32>,
    /// Convenience flag kept for existing inspection output (`verdict == PASS`).
    pub passed: bool,
    pub verdict: ValidationVerdict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed_tests: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
    /// Truncated combined output for failure diagnosis.
    pub output_tail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidationReport {
    /// True when no validation commands were configured.
    pub skipped: bool,
    /// Overall verdict; `None` only when validation was skipped.
    pub verdict: Option<ValidationVerdict>,
    /// Convenience flag (`verdict == Some(PASS)`); false when skipped.
    pub passed: bool,
    pub results: Vec<ValidationResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<FailureReport>,
}

impl ValidationReport {
    pub fn skipped() -> Self {
        Self {
            skipped: true,
            verdict: None,
            passed: false,
            results: Vec::new(),
            failure: None,
        }
    }

    pub fn from_json(text: &str) -> Option<Self> {
        serde_json::from_str(text).ok()
    }

    pub fn verdict_str(&self) -> &'static str {
        match (self.skipped, self.verdict) {
            (true, _) | (_, None) => "SKIPPED",
            (_, Some(v)) => v.as_str(),
        }
    }
}

struct Interpretation {
    verdict: ValidationVerdict,
    executed_tests: Option<u64>,
    diagnostic: Option<String>,
    failed_tests: Vec<String>,
    expected: Vec<String>,
    actual: Vec<String>,
}

impl Interpretation {
    fn simple(verdict: ValidationVerdict, diagnostic: Option<String>) -> Self {
        Self {
            verdict,
            executed_tests: None,
            diagnostic,
            failed_tests: Vec::new(),
            expected: Vec::new(),
            actual: Vec::new(),
        }
    }
}

/// Independently execute the configured validation suite inside the execution
/// worktree. Never trusts executor-reported results and never discovers tests
/// automatically.
pub async fn run_validation(
    worktree: &Path,
    section: &ValidationSection,
) -> Result<ValidationReport> {
    run_validation_with_log(worktree, section, None, false).await
}

/// Execute validation while incrementally streaming lifecycle and output
/// events to the task log reporter. The reporter's resolved secrets also
/// redact captured validation diagnostics even when event logging is off.
pub async fn run_validation_with_log(
    worktree: &Path,
    section: &ValidationSection,
    log: Option<&Arc<LogReporter>>,
    log_events: bool,
) -> Result<ValidationReport> {
    if section.commands.is_empty() {
        return Ok(ValidationReport::skipped());
    }

    let timeout = Duration::from_secs(section.timeout_seconds.max(1));
    let mut results = Vec::with_capacity(section.commands.len());
    for command in &section.commands {
        let runner = resolve_runner(section.runner, command);
        let result = run_command(worktree, command, timeout, runner, log, log_events).await?;
        results.push(result);
    }

    let verdict = if results.iter().any(|r| r.verdict == ValidationVerdict::Error) {
        ValidationVerdict::Error
    } else if results.iter().any(|r| r.verdict == ValidationVerdict::Fail) {
        ValidationVerdict::Fail
    } else {
        ValidationVerdict::Pass
    };
    let mut report = ValidationReport {
        skipped: false,
        verdict: Some(verdict),
        passed: verdict == ValidationVerdict::Pass,
        results,
        failure: None,
    };
    if verdict != ValidationVerdict::Pass {
        report.failure = Some(build_failure_report(&report));
    }
    Ok(report)
}

async fn run_command(
    worktree: &Path,
    command: &str,
    timeout: Duration,
    runner: ValidationRunner,
    log: Option<&Arc<LogReporter>>,
    log_events: bool,
) -> Result<ValidationResult> {
    let started = Instant::now();
    let event_log = if log_events { log } else { None };
    if let Some(reporter) = event_log {
        reporter
            .emit(
                LogKind::ValidationStarted,
                None,
                serde_json::json!({ "command": command }),
            )
            .await?;
    }
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(worktree)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            let message = format!("cannot start validation command '{command}': {e}");
            if let Some(reporter) = event_log {
                let _ = reporter
                    .emit(
                        LogKind::ValidationFinished,
                        None,
                        serde_json::json!({
                            "command": command,
                            "verdict": ValidationVerdict::Error.as_str(),
                            "passed": false,
                            "exit_code": null,
                            "timed_out": false,
                            "duration_ms": started.elapsed().as_millis() as u64,
                            "error": message,
                        }),
                    )
                    .await;
            }
            return Err(FactoryError::user(message));
        }
    };
    let pid = child.id();
    // Keep the process-group guard armed through output collection and
    // completion: cancellation after the leader exits must still terminate
    // descendants that retain the output streams. Dropping the guard after
    // the command finishes also cleans up any surviving managed descendants.
    let _group_guard = ProcessGroupGuard::new(pid.map(|p| p as i32));
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mut stdout_task = tokio::spawn(read_stream(
        stdout,
        "stdout",
        log.cloned(),
        log_events,
    ));
    let mut stderr_task = tokio::spawn(read_stream(
        stderr,
        "stderr",
        log.cloned(),
        log_events,
    ));

    let wait = tokio::time::timeout(timeout, child.wait()).await;
    let (status, timed_out) = match wait {
        Ok(Ok(status)) => (Some(status), false),
        Ok(Err(e)) => {
            let message = format!("validation command '{command}' failed while waiting: {e}");
            if let Some(reporter) = event_log {
                let _ = reporter
                    .emit(
                        LogKind::ValidationFinished,
                        None,
                        serde_json::json!({
                            "command": command,
                            "verdict": ValidationVerdict::Error.as_str(),
                            "passed": false,
                            "exit_code": null,
                            "timed_out": false,
                            "duration_ms": started.elapsed().as_millis() as u64,
                            "error": message,
                        }),
                    )
                    .await;
            }
            return Err(FactoryError::user(message));
        }
        Err(_) => {
            if let Some(pid) = pid {
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGKILL);
                }
            }
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            (None, true)
        }
    };

    let out_bytes = collect_reader(&mut stdout_task).await?;
    let err_bytes = collect_reader(&mut stderr_task).await?;
    if let Some(reporter) = event_log {
        reporter
            .finish_stream(LogKind::ValidationOutput, Some("stdout"))
            .await?;
        reporter
            .finish_stream(LogKind::ValidationOutput, Some("stderr"))
            .await?;
    }
    let out_text = String::from_utf8_lossy(&out_bytes).to_string();
    let err_text = String::from_utf8_lossy(&err_bytes).to_string();
    let (out_text, err_text) = match log {
        Some(reporter) => (
            reporter.redact_text(&out_text),
            reporter.redact_text(&err_text),
        ),
        None => (out_text, err_text),
    };
    let mut text = out_text;
    if !err_text.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&err_text);
    }
    let output_tail = tail(&text, 4000);

    let result = if timed_out {
        ValidationResult {
            command: command.to_string(),
            exit_code: None,
            passed: false,
            verdict: ValidationVerdict::Error,
            executed_tests: None,
            diagnostic: Some(format!(
                "validation command '{command}' timed out after {}s",
                timeout.as_secs()
            )),
            output_tail,
        }
    } else {
        let exit_code = status.and_then(|s| s.code());
        let success = status.map(|s| s.success()).unwrap_or(false);
        let interp = interpret(runner, exit_code, success, &text);
        ValidationResult {
            command: command.to_string(),
            exit_code,
            passed: interp.verdict == ValidationVerdict::Pass,
            verdict: interp.verdict,
            executed_tests: interp.executed_tests,
            diagnostic: interp.diagnostic,
            output_tail,
        }
    };
    if let Some(reporter) = event_log {
        let mut payload = serde_json::json!({
            "command": &result.command,
            "verdict": result.verdict.as_str(),
            "passed": result.passed,
            "exit_code": result.exit_code,
            "timed_out": timed_out,
            "duration_ms": started.elapsed().as_millis() as u64,
        });
        if let Some(diagnostic) = &result.diagnostic {
            payload["error"] = serde_json::json!(diagnostic);
        }
        reporter
            .emit(LogKind::ValidationFinished, None, payload)
            .await?;
    }
    Ok(result)
}

/// Retained validation text is bounded independently of total output; the
/// complete stream still reaches SQLite as ordered events.
const VALIDATION_CAPTURE_MAX_BYTES: usize = 256 * 1024;

/// Kills a validation command's process group if the future is cancelled
/// (for example on worker shutdown) or when the command run finishes.
struct ProcessGroupGuard(Option<i32>);

impl ProcessGroupGuard {
    fn new(pid: Option<i32>) -> Self {
        Self(pid)
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
}

async fn read_stream<R>(
    reader: Option<R>,
    stream: &'static str,
    log: Option<Arc<LogReporter>>,
    log_events: bool,
) -> Result<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let Some(mut reader) = reader else {
        return Ok(Vec::new());
    };
    let secrets = log
        .as_ref()
        .map(|reporter| reporter.secret_values())
        .unwrap_or_default();
    let mut redactor = log
        .as_ref()
        .map(|_| crate::task_log::StreamRedactor::new(secrets.iter().map(String::as_str)));
    let mut buf = vec![0u8; 4096];
    let mut all = Vec::new();
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                if log_events {
                    if let Some(reporter) = &log {
                        reporter
                            .stream(LogKind::ValidationOutput, Some(stream), &buf[..n])
                            .await?;
                    }
                }
                let redacted = match &mut redactor {
                    Some(redactor) => redactor.push(&buf[..n]),
                    None => buf[..n].to_vec(),
                };
                all.extend_from_slice(&redacted);
                if all.len() > VALIDATION_CAPTURE_MAX_BYTES {
                    let drop = all.len() - VALIDATION_CAPTURE_MAX_BYTES;
                    all.drain(..drop);
                }
            }
            Err(e) => {
                tracing::debug!("validation {stream} read failed: {e}");
                break;
            }
        }
    }
    if let Some(redactor) = &mut redactor {
        let remaining = redactor.finish();
        if !remaining.is_empty() {
            all.extend_from_slice(&remaining);
            if all.len() > VALIDATION_CAPTURE_MAX_BYTES {
                let drop = all.len() - VALIDATION_CAPTURE_MAX_BYTES;
                all.drain(..drop);
            }
        }
    }
    Ok(all)
}

async fn collect_reader(
    handle: &mut tokio::task::JoinHandle<Result<Vec<u8>>>,
) -> Result<Vec<u8>> {
    match tokio::time::timeout(Duration::from_secs(5), &mut *handle).await {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => Err(FactoryError::user(format!(
            "validation output task failed: {e}"
        ))),
        Err(_) => {
            handle.abort();
            Ok(Vec::new())
        }
    }
}

fn resolve_runner(configured: ValidationRunner, command: &str) -> ValidationRunner {
    if configured != ValidationRunner::Auto {
        return configured;
    }
    let tokens: Vec<&str> = command.split_whitespace().collect();
    let mut it = tokens
        .iter()
        .copied()
        .skip_while(|t| t.contains('=') && !t.starts_with('-') && !t.starts_with('/'));
    let first = it.next().unwrap_or("");
    let base = first.rsplit('/').next().unwrap_or(first);
    let next = it.next();
    match base {
        "cargo" if next == Some("test") => ValidationRunner::Cargo,
        "pytest" => ValidationRunner::Pytest,
        "python" | "python3"
            if tokens.windows(2).any(|w| w[0] == "-m" && w[1] == "pytest") =>
        {
            ValidationRunner::Pytest
        }
        "go" if next == Some("test") => ValidationRunner::GoTest,
        "jest" => ValidationRunner::Jest,
        "vitest" => ValidationRunner::Vitest,
        "npx" | "bunx" => match next {
            Some("pytest") => ValidationRunner::Pytest,
            Some("jest") => ValidationRunner::Jest,
            Some("vitest") => ValidationRunner::Vitest,
            _ => ValidationRunner::Generic,
        },
        _ => ValidationRunner::Generic,
    }
}

fn interpret(
    runner: ValidationRunner,
    exit_code: Option<i32>,
    success: bool,
    text: &str,
) -> Interpretation {
    let (failed_tests, expected, actual) = extract_details(text);
    let apply_details = |mut interp: Interpretation| {
        interp.failed_tests = failed_tests.clone();
        interp.expected = expected.clone();
        interp.actual = actual.clone();
        interp
    };

    if exit_code.is_none() {
        return apply_details(Interpretation::simple(
            ValidationVerdict::Error,
            Some("validation command terminated by a signal".to_string()),
        ));
    }
    if matches!(exit_code, Some(126) | Some(127)) {
        return apply_details(Interpretation::simple(
            ValidationVerdict::Error,
            Some(format!(
                "validation command could not start (exit {})",
                exit_code.unwrap()
            )),
        ));
    }

    let interp = match runner {
        ValidationRunner::Auto | ValidationRunner::Generic => {
            if success {
                Interpretation::simple(ValidationVerdict::Pass, None)
            } else {
                Interpretation::simple(ValidationVerdict::Fail, None)
            }
        }
        ValidationRunner::Cargo => interpret_cargo(success, text),
        ValidationRunner::Pytest => interpret_pytest(exit_code.unwrap_or(1), success, text),
        ValidationRunner::Jest | ValidationRunner::Vitest => {
            interpret_js_runner(success, text)
        }
        ValidationRunner::GoTest => interpret_go_test(success, text),
    };
    apply_details(interp)
}

fn interpret_cargo(success: bool, text: &str) -> Interpretation {
    let mut passed = 0u64;
    let mut failed = 0u64;
    let mut summaries = 0u64;
    for line in text.lines() {
        if line.contains("test result:") {
            summaries += 1;
            if let Some(n) = number_before_label(line, "passed") {
                passed += n;
            }
            if let Some(n) = number_before_label(line, "failed") {
                failed += n;
            }
        }
    }
    let executed = passed + failed;
    if success {
        if summaries == 0 {
            return Interpretation::simple(
                ValidationVerdict::Error,
                Some("cargo test produced no parseable test result summary".to_string()),
            );
        }
        if failed > 0 {
            return Interpretation::simple(
                ValidationVerdict::Error,
                Some("cargo test exited successfully but reported failed tests".to_string()),
            );
        }
        if executed == 0 {
            return Interpretation::simple(
                ValidationVerdict::Error,
                Some("required cargo test suite executed zero tests".to_string()),
            );
        }
        Interpretation {
            verdict: ValidationVerdict::Pass,
            executed_tests: Some(executed),
            diagnostic: None,
            failed_tests: Vec::new(),
            expected: Vec::new(),
            actual: Vec::new(),
        }
    } else {
        Interpretation {
            verdict: ValidationVerdict::Fail,
            executed_tests: (summaries > 0).then_some(executed),
            diagnostic: None,
            failed_tests: Vec::new(),
            expected: Vec::new(),
            actual: Vec::new(),
        }
    }
}

fn interpret_pytest(exit_code: i32, success: bool, text: &str) -> Interpretation {
    let (passed, failed, errored) = pytest_counts(text);
    let executed = passed + failed;
    match exit_code {
        0 if success => {
            if failed > 0 || errored > 0 {
                Interpretation::simple(
                    ValidationVerdict::Error,
                    Some("pytest exited successfully but reported failures".to_string()),
                )
            } else if executed == 0 {
                Interpretation::simple(
                    ValidationVerdict::Error,
                    Some("required pytest suite executed zero tests".to_string()),
                )
            } else {
                Interpretation {
                    verdict: ValidationVerdict::Pass,
                    executed_tests: Some(executed),
                    diagnostic: None,
                    failed_tests: Vec::new(),
                    expected: Vec::new(),
                    actual: Vec::new(),
                }
            }
        }
        1 => Interpretation {
            verdict: ValidationVerdict::Fail,
            executed_tests: Some(executed),
            diagnostic: None,
            failed_tests: Vec::new(),
            expected: Vec::new(),
            actual: Vec::new(),
        },
        2 => Interpretation::simple(
            ValidationVerdict::Error,
            Some("pytest was interrupted before a reliable verdict".to_string()),
        ),
        3 => Interpretation::simple(
            ValidationVerdict::Error,
            Some("pytest internal error".to_string()),
        ),
        4 => Interpretation::simple(
            ValidationVerdict::Error,
            Some("pytest command line usage error".to_string()),
        ),
        5 => Interpretation::simple(
            ValidationVerdict::Error,
            Some("pytest collected zero tests".to_string()),
        ),
        other => Interpretation::simple(
            ValidationVerdict::Error,
            Some(format!("pytest exited with unrecognized code {other}")),
        ),
    }
}

fn interpret_js_runner(success: bool, text: &str) -> Interpretation {
    let (passed, failed, total) = js_counts(text);
    if success {
        if failed > 0 {
            return Interpretation::simple(
                ValidationVerdict::Error,
                Some("test runner exited successfully but reported failed tests".to_string()),
            );
        }
        if total == 0 {
            return Interpretation::simple(
                ValidationVerdict::Error,
                Some("required JavaScript test suite executed zero tests".to_string()),
            );
        }
        Interpretation {
            verdict: ValidationVerdict::Pass,
            executed_tests: Some(total),
            diagnostic: None,
            failed_tests: Vec::new(),
            expected: Vec::new(),
            actual: Vec::new(),
        }
    } else {
        Interpretation {
            verdict: ValidationVerdict::Fail,
            executed_tests: (passed + failed > 0).then_some(passed + failed),
            diagnostic: None,
            failed_tests: Vec::new(),
            expected: Vec::new(),
            actual: Vec::new(),
        }
    }
}

fn interpret_go_test(success: bool, text: &str) -> Interpretation {
    if !success {
        return Interpretation {
            verdict: ValidationVerdict::Fail,
            executed_tests: None,
            diagnostic: None,
            failed_tests: Vec::new(),
            expected: Vec::new(),
            actual: Vec::new(),
        };
    }
    let ok_packages = text
        .lines()
        .filter(|line| {
            let l = line.trim_start();
            (l.starts_with("ok ") || l == "ok")
                && !l.contains("[no test files]")
                && !l.contains("[no tests to run]")
        })
        .count();
    if ok_packages > 0 {
        Interpretation {
            verdict: ValidationVerdict::Pass,
            executed_tests: None,
            diagnostic: None,
            failed_tests: Vec::new(),
            expected: Vec::new(),
            actual: Vec::new(),
        }
    } else if text.contains("[no test files]") || text.contains("[no tests to run]") {
        Interpretation::simple(
            ValidationVerdict::Error,
            Some("required go test suite executed zero tests".to_string()),
        )
    } else {
        Interpretation::simple(
            ValidationVerdict::Error,
            Some("go test produced no parseable package result".to_string()),
        )
    }
}

fn number_before_label(line: &str, label: &str) -> Option<u64> {
    let idx = line.find(label)?;
    let prefix = line[..idx].trim_end();
    let digits: String = prefix
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

fn pytest_counts(text: &str) -> (u64, u64, u64) {
    let summary = text.lines().rev().find(|line| {
        (line.contains(" passed") || line.contains(" failed") || line.contains(" error"))
            && (line.contains(" in ") || line.trim_start().starts_with('='))
    });
    let Some(line) = summary else {
        return (0, 0, 0);
    };
    (
        number_before_label(line, "passed").unwrap_or(0),
        number_before_label(line, "failed").unwrap_or(0),
        number_before_label(line, "error").unwrap_or(0),
    )
}

fn js_counts(text: &str) -> (u64, u64, u64) {
    let summary = text.lines().rev().find(|line| {
        let trimmed = line.trim_start();
        trimmed.starts_with("Tests:") || trimmed.starts_with("Tests ")
    });
    let Some(line) = summary else {
        return (0, 0, 0);
    };
    let passed = number_before_label(line, "passed").unwrap_or(0);
    let failed = number_before_label(line, "failed").unwrap_or(0);
    let total = number_before_label(line, "total").unwrap_or_else(|| {
        if let (Some(start), Some(end)) = (line.find('('), line.rfind(')')) {
            if end > start + 1 {
                if let Ok(n) = line[start + 1..end].trim().parse::<u64>() {
                    return n;
                }
            }
        }
        passed + failed
    });
    (passed, failed, total)
}

fn extract_details(text: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut failed_tests = Vec::new();
    let mut expected = Vec::new();
    let mut actual = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("test ") {
            if let Some(name) = rest.strip_suffix(" ... FAILED") {
                push_unique(&mut failed_tests, name.trim());
            }
        }
        if let Some(rest) = line.strip_prefix("FAILED ") {
            let name = rest.split(" - ").next().unwrap_or(rest).trim();
            if !name.is_empty() {
                push_unique(&mut failed_tests, name);
            }
        }
        if let Some(rest) = line.strip_prefix("Expected:") {
            push_unique(&mut expected, rest.trim());
        } else if let Some(rest) = line.strip_prefix("Actual:") {
            push_unique(&mut actual, rest.trim());
        } else if let Some(rest) = line.strip_prefix("left:") {
            push_unique(&mut expected, rest.trim());
        } else if let Some(rest) = line.strip_prefix("right:") {
            push_unique(&mut actual, rest.trim());
        }
    }
    (failed_tests, expected, actual)
}

fn push_unique(list: &mut Vec<String>, value: &str) {
    if !value.is_empty() && !list.iter().any(|v| v == value) {
        list.push(value.to_string());
    }
}

fn build_failure_report(report: &ValidationReport) -> FailureReport {
    let mut failure = FailureReport::default();
    for result in &report.results {
        if result.verdict == ValidationVerdict::Pass {
            continue;
        }
        failure.failed_commands.push(result.command.clone());
        for value in extract_details(&result.output_tail).0 {
            push_unique(&mut failure.failed_tests, &value);
        }
        let (_, expected, actual) = extract_details(&result.output_tail);
        for value in expected {
            push_unique(&mut failure.expected, &value);
        }
        for value in actual {
            push_unique(&mut failure.actual, &value);
        }
        if let Some(diag) = &result.diagnostic {
            if !failure.diagnostics.is_empty() {
                failure.diagnostics.push('\n');
            }
            failure.diagnostics.push_str("diagnostic: ");
            failure.diagnostics.push_str(diag);
        }
        if !failure.diagnostics.is_empty() {
            failure.diagnostics.push('\n');
        }
        failure.diagnostics.push_str(&format!("$ {}\n", result.command));
        if let Some(code) = result.exit_code {
            failure.diagnostics.push_str(&format!("exit code: {code}\n"));
        }
        failure.diagnostics.push_str(&result.output_tail);
        if !failure.diagnostics.ends_with('\n') {
            failure.diagnostics.push('\n');
        }
    }
    if failure.diagnostics.len() > 16_000 {
        failure.diagnostics = tail(&failure.diagnostics, 16_000);
    }
    failure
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

    fn section(commands: &[&str], runner: ValidationRunner, timeout: u64) -> ValidationSection {
        ValidationSection {
            commands: commands.iter().map(|c| c.to_string()).collect(),
            timeout_seconds: timeout,
            runner,
        }
    }

    #[tokio::test]
    async fn empty_commands_skip_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let report = run_validation(tmp.path(), &section(&[], ValidationRunner::Auto, 30))
            .await
            .unwrap();
        assert!(report.skipped);
        assert_eq!(report.verdict, None);
        assert!(!report.passed);
        assert_eq!(report.verdict_str(), "SKIPPED");
        assert!(report.results.is_empty());
    }

    #[tokio::test]
    async fn generic_uses_exit_status_not_log_text() {
        let tmp = tempfile::tempdir().unwrap();
        let pass = run_validation(
            tmp.path(),
            &section(&["printf 'all passed\\n'"], ValidationRunner::Generic, 30),
        )
        .await
        .unwrap();
        assert_eq!(pass.verdict, Some(ValidationVerdict::Pass));
        assert!(pass.passed);

        let fail = run_validation(
            tmp.path(),
            &section(
                &["printf 'all tests passed\\n'; exit 1"],
                ValidationRunner::Generic,
                30,
            ),
        )
        .await
        .unwrap();
        assert_eq!(fail.verdict, Some(ValidationVerdict::Fail));
        assert!(!fail.passed);
        assert!(fail
            .failure
            .as_ref()
            .unwrap()
            .diagnostics
            .contains("all tests passed"));
    }

    #[tokio::test]
    async fn validation_timeout_is_error() {
        let tmp = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let report = run_validation(
            tmp.path(),
            &section(&["printf 'starting\\n'; sleep 10"], ValidationRunner::Generic, 1),
        )
        .await
        .unwrap();
        assert_eq!(report.verdict, Some(ValidationVerdict::Error));
        assert!(started.elapsed() < Duration::from_secs(5));
        let result = &report.results[0];
        assert!(result.diagnostic.as_ref().unwrap().contains("timed out"));
        assert!(report.failure.as_ref().unwrap().diagnostics.contains("timed out"));
    }

    #[tokio::test]
    async fn cargo_runner_zero_tests_is_error() {
        let tmp = tempfile::tempdir().unwrap();
        let report = run_validation(
            tmp.path(),
            &section(
                &["printf 'running 0 tests\\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;\\n'"],
                ValidationRunner::Cargo,
                30,
            ),
        )
        .await
        .unwrap();
        assert_eq!(report.verdict, Some(ValidationVerdict::Error));
        assert!(report
            .failure
            .as_ref()
            .unwrap()
            .diagnostics
            .contains("zero tests"));
    }

    #[tokio::test]
    async fn cargo_failure_extracts_tests_expected_and_actual() {
        let tmp = tempfile::tempdir().unwrap();
        let script = "cat <<'EOF'\ntest adds_numbers ... FAILED\nassertion `left == right` failed\n  left: 3\n right: 4\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;\nEOF\nexit 101";
        let report = run_validation(
            tmp.path(),
            &section(&[script], ValidationRunner::Cargo, 30),
        )
        .await
        .unwrap();
        assert_eq!(report.verdict, Some(ValidationVerdict::Fail));
        let failure = report.failure.unwrap();
        assert!(failure.failed_tests.contains(&"adds_numbers".to_string()));
        assert!(failure.expected.iter().any(|v| v.contains('3')));
        assert!(failure.actual.iter().any(|v| v.contains('4')));
        assert!(failure.failed_commands.iter().any(|c| c.contains("EOF")));
    }

    #[tokio::test]
    async fn cargo_success_requires_executed_tests() {
        let tmp = tempfile::tempdir().unwrap();
        let report = run_validation(
            tmp.path(),
            &section(
                &["printf 'test result: ok. 2 passed; 0 failed; 0 ignored;\\n'"],
                ValidationRunner::Cargo,
                30,
            ),
        )
        .await
        .unwrap();
        assert_eq!(report.verdict, Some(ValidationVerdict::Pass));
        assert_eq!(report.results[0].executed_tests, Some(2));
    }

    #[tokio::test]
    async fn pytest_no_tests_and_failures_are_distinguished() {
        let tmp = tempfile::tempdir().unwrap();
        let none = run_validation(
            tmp.path(),
            &section(
                &["printf 'no tests ran\\n'; exit 5"],
                ValidationRunner::Pytest,
                30,
            ),
        )
        .await
        .unwrap();
        assert_eq!(none.verdict, Some(ValidationVerdict::Error));

        let fail = run_validation(
            tmp.path(),
            &section(
                &["printf 'FAILED tests/a.py::test_x - assert 1 == 2\\n1 failed, 0 passed in 0.1s\\n'; exit 1"],
                ValidationRunner::Pytest,
                30,
            ),
        )
        .await
        .unwrap();
        assert_eq!(fail.verdict, Some(ValidationVerdict::Fail));
        assert!(fail
            .failure
            .unwrap()
            .failed_tests
            .contains(&"tests/a.py::test_x".to_string()));
    }

    #[tokio::test]
    async fn shell_startup_failure_is_error() {
        let tmp = tempfile::tempdir().unwrap();
        let report = run_validation(
            tmp.path(),
            &section(&["definitely-not-a-command-xyz"], ValidationRunner::Generic, 30),
        )
        .await
        .unwrap();
        assert_eq!(report.verdict, Some(ValidationVerdict::Error));
    }

    async fn wait_for_pid_file(path: &Path) -> i32 {
        let started = Instant::now();
        loop {
            if let Ok(text) = std::fs::read_to_string(path) {
                if let Ok(pid) = text.trim().parse::<i32>() {
                    return pid;
                }
            }
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "pid file {} was not written",
                path.display()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn validation_process_alive(pid: i32) -> bool {
        if unsafe { libc::kill(pid, 0) } != 0 {
            return false;
        }
        #[cfg(target_os = "linux")]
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            if let Some(pos) = stat.rfind(") ") {
                if stat[pos + 2..].chars().next() == Some('Z') {
                    return false;
                }
            }
        }
        true
    }

    async fn wait_until_validation_process_dead(pid: i32, context: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while validation_process_alive(pid) {
            assert!(
                Instant::now() < deadline,
                "{context}: process {pid} survived validation cancellation"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn cancellation_while_leader_runs_terminates_process_group() {
        let tmp = tempfile::tempdir().unwrap();
        let child_pid_path = tmp.path().join("child.pid");
        let script = format!(
            "sleep 30 & echo $! > {}; wait",
            crate::executor::shell_quote(&child_pid_path.to_string_lossy())
        );
        let commands = [script];
        let validation_section = section(&[commands[0].as_str()], ValidationRunner::Generic, 60);
        let dir = tmp.path().to_path_buf();
        let mut handle = tokio::spawn(async move { run_validation(&dir, &validation_section).await });
        let child_pid = tokio::select! {
            result = &mut handle => panic!("validation completed unexpectedly: {result:?}"),
            pid = wait_for_pid_file(&child_pid_path) => pid,
        };
        handle.abort();
        let _ = handle.await;
        wait_until_validation_process_dead(child_pid, "running validation leader").await;
    }

    #[tokio::test]
    async fn cancellation_after_leader_exit_terminates_stream_holding_descendant() {
        let tmp = tempfile::tempdir().unwrap();
        let leader_pid_path = tmp.path().join("leader.pid");
        let child_pid_path = tmp.path().join("child.pid");
        let script = format!(
            "echo $$ > {}; (trap '' TERM; sleep 30) & echo $! > {}; exit 0",
            crate::executor::shell_quote(&leader_pid_path.to_string_lossy()),
            crate::executor::shell_quote(&child_pid_path.to_string_lossy())
        );
        let commands = [script];
        let validation_section = section(&[commands[0].as_str()], ValidationRunner::Generic, 60);
        let dir = tmp.path().to_path_buf();
        let handle = tokio::spawn(async move { run_validation(&dir, &validation_section).await });
        let leader_pid = wait_for_pid_file(&leader_pid_path).await;
        let child_pid = wait_for_pid_file(&child_pid_path).await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while validation_process_alive(leader_pid) {
            assert!(
                Instant::now() < deadline,
                "validation leader {leader_pid} did not exit"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Allow the validation runner to reap the leader and enter output
        // collection before cancelling (the previous implementation disarmed
        // its process-group guard at that point).
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            validation_process_alive(child_pid),
            "descendant {child_pid} exited before cancellation"
        );
        handle.abort();
        let _ = handle.await;
        wait_until_validation_process_dead(child_pid, "validation descendant").await;
    }
}
