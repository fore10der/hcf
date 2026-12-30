//! Outbound Telegram notifications: message formatting, Bot API delivery and
//! the worker-driven dispatcher for the transactional SQLite outbox.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::error::{FactoryError, Result};
use crate::secrets::{self, CredentialStore, MachineConfig, NativeCredentialStore};
use crate::storage::Store;

/// Native credential entry holding the Telegram bot token. It is never part
/// of the executor secret injection allowlist.
pub const TELEGRAM_SECRET_NAME: &str = "telegram-bot-token";

/// Env-backend credential name for the Telegram bot token.
pub const TELEGRAM_TOKEN_ENV_NAME: &str = "TELEGRAM_BOT_TOKEN";

pub const DEFAULT_TELEGRAM_API_BASE: &str = "https://api.telegram.org";

/// Maximum delivery attempts per outbox notification.
pub const MAX_DELIVERY_ATTEMPTS: i64 = 5;

/// Telegram's hard limit for one text message. Advisor detail is shortened to
/// stay within this bound while retaining counts and the task reference.
pub const MAX_TELEGRAM_MESSAGE_CHARS: usize = 4096;

pub const TEST_MESSAGE: &str = "✅ Factory test notification\n\nTelegram notifications are configured correctly.";

/// Failure from one delivery attempt. `retry_after_secs` is set when Telegram
/// reports a rate limit; messages are already scrubbed of the bot token.
#[derive(Debug, Clone)]
pub struct TelegramError {
    pub retry_after_secs: Option<u64>,
    pub message: String,
}

/// Transport abstraction for Telegram `sendMessage`.
#[async_trait]
pub trait TelegramSender: Send + Sync {
    async fn send_message(
        &self,
        token: &str,
        chat_id: &str,
        text: &str,
    ) -> std::result::Result<(), TelegramError>;
}

/// Telegram Bot API client over HTTPS. Request URLs contain the bot token and
/// are never logged or included in returned errors.
pub struct HttpTelegramSender {
    client: reqwest::Client,
    api_base: String,
}

impl HttpTelegramSender {
    pub fn new() -> Self {
        Self::with_api_base(telegram_api_base())
    }

    pub fn with_api_base(api_base: impl Into<String>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            api_base: api_base.into().trim_end_matches('/').to_string(),
        }
    }
}

impl Default for HttpTelegramSender {
    fn default() -> Self {
        Self::new()
    }
}

fn telegram_api_base() -> String {
    for key in [
        "FACTORY_TELEGRAM_API_BASE",
        "TELEGRAM_API_BASE",
        "FACTORY_TELEGRAM_API_URL",
        "TELEGRAM_API_URL",
    ] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim().trim_end_matches('/');
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    DEFAULT_TELEGRAM_API_BASE.to_string()
}

/// Remove any accidental token occurrence from diagnostic text.
pub fn sanitize_token(text: &str, token: &str) -> String {
    if token.is_empty() {
        return text.to_string();
    }
    text.replace(token, "[redacted]")
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max).collect();
        out.push('…');
        out
    }
}

fn parse_retry_after_text(text: &str) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find("retry after")?;
    let rest = &lower[idx + "retry after".len()..];
    let digits: String = rest
        .trim_start_matches(|c: char| !c.is_ascii_digit())
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

#[async_trait]
impl TelegramSender for HttpTelegramSender {
    async fn send_message(
        &self,
        token: &str,
        chat_id: &str,
        text: &str,
    ) -> std::result::Result<(), TelegramError> {
        let url = format!("{}/bot{}/sendMessage", self.api_base, token);
        let response = self
            .client
            .post(&url)
            .json(&serde_json::json!({ "chat_id": chat_id, "text": text }))
            .send()
            .await
            .map_err(|e| TelegramError {
                retry_after_secs: None,
                message: format!(
                    "request failed: {}",
                    sanitize_token(&e.without_url().to_string(), token)
                ),
            })?;

        let status = response.status();
        let header_retry = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|value| {
                value
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .or_else(|| parse_retry_after_text(value))
            });
        let body = response.text().await.unwrap_or_default();
        let parsed: Option<serde_json::Value> = serde_json::from_str(&body).ok();
        let ok = parsed
            .as_ref()
            .and_then(|v| v.get("ok"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if status.is_success() && ok {
            return Ok(());
        }

        let error_code = parsed
            .as_ref()
            .and_then(|v| v.get("error_code"))
            .and_then(|v| v.as_i64())
            .map(|c| c.to_string())
            .unwrap_or_else(|| status.as_u16().to_string());
        let description = parsed
            .as_ref()
            .and_then(|v| v.get("description"))
            .and_then(|v| v.as_str())
            .map(|s| truncate_chars(s, 200))
            .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
        let retry_after = parsed
            .as_ref()
            .and_then(|v| v.pointer("/parameters/retry_after"))
            .and_then(|v| v.as_u64())
            .or(header_retry)
            .or_else(|| parse_retry_after_text(&description));
        Err(TelegramError {
            retry_after_secs: retry_after,
            message: sanitize_token(
                &format!("Telegram API error {error_code}: {description}"),
                token,
            ),
        })
    }
}

/// Values rendered into one notification message. Raw executor logs and
/// secrets are never part of this structure.
pub struct NotificationDetails<'a> {
    pub event: &'a str,
    pub project: &'a str,
    pub task_id: &'a str,
    pub title: &'a str,
    pub branch: Option<&'a str>,
    pub duration_secs: Option<i64>,
    pub commit: Option<&'a str>,
    pub failure_stage: Option<&'a str>,
    pub failure_reason: Option<&'a str>,
}

pub fn format_duration(total_secs: i64) -> String {
    let total = total_secs.max(0);
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

fn concise_reason(reason: &str) -> String {
    let single_line = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&single_line, 200)
}

fn base_lines(details: &NotificationDetails<'_>) -> Vec<String> {
    let header = match details.event {
        "running" => "▶️ Task running",
        "completed" => "✅ Task completed",
        "failed" => "❌ Task failed",
        "interrupted" => "⚠️ Task interrupted",
        "validating" => "🔎 Task validating",
        "withdrawn" => "↩️ Task withdrawn",
        "paused" => "⏸️ Task paused",
        "resumed" => "▶️ Task resumed",
        "retried" => "🔁 Task retried",
        other => return vec![format!("Task update: {other}")],
    };
    let mut lines = vec![
        header.to_string(),
        String::new(),
        format!("Project: {}", details.project),
        format!("Task: {} — {}", details.task_id, details.title),
        format!("Status: {}", details.event),
    ];
    if let Some(branch) = details.branch.filter(|b| !b.is_empty()) {
        lines.push(format!("Branch: {branch}"));
    }
    if let Some(secs) = details.duration_secs {
        lines.push(format!("Duration: {}", format_duration(secs)));
    }
    if let Some(commit) = details.commit.filter(|c| !c.is_empty()) {
        lines.push(format!("Commit: {commit}"));
    }
    if matches!(details.event, "failed" | "interrupted") {
        if let Some(stage) = details.failure_stage.filter(|s| !s.is_empty()) {
            lines.push(format!("Stage: {stage}"));
        }
        if let Some(reason) = details.failure_reason.filter(|s| !s.is_empty()) {
            lines.push(format!("Reason: {}", concise_reason(reason)));
        }
    }
    lines
}

pub fn format_message(details: &NotificationDetails<'_>) -> String {
    base_lines(details).join("\n")
}

/// Advisor outcome or lifecycle content rendered into one notification.
/// Callers redact every field before construction; raw agent output, prompts
/// and full specifications are never part of this structure.
pub struct AdvisorNotification<'a> {
    /// `outcome`, `started`, `changes_requested` or `approved`.
    pub kind: &'a str,
    /// `APPROVED`, `EXHAUSTED`, `ERROR` or `IN_PROGRESS`.
    pub status: &'a str,
    pub reviewer: Option<&'a str>,
    pub used_rounds: u32,
    pub allowed_rounds: u32,
    pub resolved: u32,
    pub remaining: u32,
    pub total: u32,
    pub exhaustion_cause: Option<&'a str>,
    pub error_kind: Option<&'a str>,
    pub error_detail: Option<&'a str>,
    /// Actual task outcome when terminal (`SUCCEEDED`, `EXHAUSTED`, `ERROR`, …).
    pub task_outcome: Option<&'a str>,
    /// Actual terminal event (`completed`, `failed`, `interrupted`) when known.
    pub task_event: Option<&'a str>,
    pub task_commit: Option<&'a str>,
    pub round: Option<u32>,
    pub max_rounds: Option<u32>,
    pub rounds_remaining: Option<u32>,
    pub attempts_remaining: Option<u32>,
    pub findings: &'a [crate::storage::AdvisorUnresolved],
}

fn truncate_line(text: &str, max: usize) -> String {
    let single = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if max <= 1 {
        return String::new();
    }
    truncate_chars(&single, max.saturating_sub(1))
}

fn advisor_header(event: &str, kind: &str) -> String {
    match event {
        "advisory_started" => "🔎 Advisor review started".to_string(),
        "advisory_changes_requested" => "🛠️ Advisor requested changes".to_string(),
        "advisory_approved" => "✅ Advisor approved".to_string(),
        "advisory_exhausted" => "⚠️ Advisor exhausted".to_string(),
        "advisory_failed" => "❌ Advisor failed".to_string(),
        _ => match kind {
            "started" => "🔎 Advisor review started".to_string(),
            "changes_requested" => "🛠️ Advisor requested changes".to_string(),
            "approved" => "✅ Advisor approved".to_string(),
            _ => "Advisor update".to_string(),
        },
    }
}

fn advisor_summary_lines(advisor: &AdvisorNotification<'_>) -> Vec<String> {
    let mut lines = vec![format!("Advisor status: {}", advisor.status)];
    if let Some(alias) = advisor.reviewer.filter(|a| !a.is_empty()) {
        lines.push(format!("Reviewer: {}", truncate_line(alias, 80)));
    }
    if matches!(advisor.kind, "started" | "changes_requested") {
        match (advisor.round, advisor.max_rounds) {
            (Some(round), Some(max)) => lines.push(format!("Round: {round}/{max}")),
            (Some(round), None) => lines.push(format!("Round: {round}")),
            _ => {}
        }
        if let Some(remaining) = advisor.rounds_remaining {
            lines.push(format!("Rounds remaining: {remaining}"));
        }
        if let Some(remaining) = advisor.attempts_remaining {
            lines.push(format!("Attempts remaining: {remaining}"));
        }
    } else {
        lines.push(format!(
            "Rounds: {}/{}",
            advisor.used_rounds, advisor.allowed_rounds
        ));
    }
    lines.push(format!(
        "Blockers: {} resolved, {} remaining ({} total)",
        advisor.resolved, advisor.remaining, advisor.total
    ));
    if let Some(outcome) = advisor.task_outcome.filter(|s| !s.is_empty()) {
        lines.push(format!("Task outcome: {}", truncate_line(outcome, 80)));
    }
    if let Some(cause) = advisor.exhaustion_cause.filter(|s| !s.is_empty()) {
        let meaning = match cause {
            "round_budget" => "round budget exhausted",
            "attempt_budget" => "attempt budget exhausted",
            "both" => "round and attempt budgets exhausted",
            _ => "budget exhausted",
        };
        lines.push(format!("Exhaustion cause: {cause} — {meaning}"));
    }
    if advisor.status == "ERROR" {
        let kind = advisor.error_kind.filter(|s| !s.is_empty()).unwrap_or("error");
        let cause = match kind {
            "timeout" => {
                "reviewer timed out; check the reviewer timeout setting and retry the task"
            }
            "invalid_response" => {
                "reviewer returned an invalid response; inspect `factory advisory` diagnostics and retry the task"
            }
            "isolation_failure" => {
                "reviewer sandbox is unavailable; verify sandbox support and permissions, then retry the task"
            }
            "process_failure" => {
                "reviewer process failed; inspect `factory advisory` diagnostics and retry the task"
            }
            "interrupted" => "reviewer invocation was interrupted; retry the task",
            _ => "review failed; inspect `factory advisory` diagnostics and retry the task",
        };
        let mut line = format!("Advisor error: {kind} — {cause}");
        // Parser and interruption diagnostics describe the protocol failure,
        // never raw reviewer output. Timeout/process failures keep the safe
        // kind-based cause only.
        if matches!(kind, "invalid_response" | "isolation_failure" | "interrupted") {
            if let Some(detail) = advisor.error_detail.filter(|s| !s.is_empty()) {
                line.push_str(&format!(" ({})", truncate_line(detail, 160)));
            }
        }
        lines.push(line);
    }
    lines
}

fn advisor_action_line(advisor: &AdvisorNotification<'_>) -> Option<String> {
    let event = advisor.task_event.unwrap_or("");
    let commit = advisor.task_commit.filter(|c| !c.is_empty());
    match advisor.status {
        "EXHAUSTED" => Some(match (event, commit) {
            ("completed", Some(commit)) => format!(
                "Advisory result: HCF committed with warnings (commit {}); unresolved blockers remain.",
                truncate_line(commit, 64)
            ),
            ("completed", None) => "Advisory result: HCF finalized with advisory warnings; no commit was recorded. Unresolved blockers remain.".to_string(),
            _ => "Advisory result: HCF stopped for review; no commit was created. Unresolved blockers remain.".to_string(),
        }),
        "ERROR" => Some("Advisory result: HCF stopped on advisory error; no commit was created and the work is preserved for review.".to_string()),
        "APPROVED" => Some(if event == "completed" {
            "Advisory result: approved; see the actual task outcome and commit above.".to_string()
        } else {
            "Advisory result: approved review; approval alone does not create a commit.".to_string()
        }),
        "IN_PROGRESS" if advisor.kind == "changes_requested" => {
            let detail = match (advisor.attempts_remaining, advisor.rounds_remaining) {
                (Some(attempts), Some(rounds)) => format!(
                    "Repair: HCF will run a repair attempt ({attempts} attempts and {rounds} rounds remaining)."
                ),
                (Some(attempts), None) => {
                    format!("Repair: HCF will run a repair attempt ({attempts} attempts remaining).")
                }
                (None, Some(rounds)) => {
                    format!("Repair: HCF will run a repair attempt ({rounds} rounds remaining).")
                }
                (None, None) => "Repair: HCF will run a repair attempt.".to_string(),
            };
            Some(detail)
        }
        _ => None,
    }
}

fn bound_advisor_message(message: String, task_id: &str, max: usize) -> String {
    if message.chars().count() <= max {
        return message;
    }
    let reference = format!("\nDetails: factory show {task_id}");
    let reference_chars = reference.chars().count();
    if reference_chars + 1 >= max {
        return message.chars().take(max).collect();
    }
    let body_budget = max - reference_chars - 1;
    let mut out: String = message.chars().take(body_budget).collect();
    out.push('…');
    out.push_str(&reference);
    out
}

fn advisor_terminal_base_lines(details: &NotificationDetails<'_>) -> Vec<String> {
    let header = match details.event {
        "completed" => "✅ Task completed",
        "failed" => "❌ Task failed",
        "interrupted" => "⚠️ Task interrupted",
        other => return vec![format!("Task update: {other}")],
    };
    let mut lines = vec![
        header.to_string(),
        String::new(),
        format!("Project: {}", truncate_line(details.project, 80)),
        format!(
            "Task: {} — {}",
            details.task_id,
            truncate_line(details.title, 120)
        ),
        format!("Status: {}", details.event),
    ];
    if let Some(branch) = details.branch.filter(|b| !b.is_empty()) {
        lines.push(format!("Branch: {}", truncate_line(branch, 120)));
    }
    if let Some(secs) = details.duration_secs {
        lines.push(format!("Duration: {}", format_duration(secs)));
    }
    if let Some(commit) = details.commit.filter(|c| !c.is_empty()) {
        lines.push(format!("Commit: {}", truncate_line(commit, 64)));
    }
    if matches!(details.event, "failed" | "interrupted") {
        if let Some(stage) = details.failure_stage.filter(|s| !s.is_empty()) {
            lines.push(format!("Stage: {}", truncate_line(stage, 64)));
        }
        if let Some(reason) = details.failure_reason.filter(|s| !s.is_empty()) {
            lines.push(format!("Reason: {}", concise_reason(reason)));
        }
    }
    lines
}

/// Format an advisor notification. Terminal messages keep the ordinary task
/// header and append advisor outcome detail; advisory-only events use their
/// own header. Findings are shortened to the transport bound while retaining
/// total counts, omitted count and a `factory show <task>` reference.
pub fn format_advisor_message(
    details: &NotificationDetails<'_>,
    advisor: &AdvisorNotification<'_>,
) -> String {
    let terminal_event = matches!(details.event, "completed" | "failed" | "interrupted");
    let mut lines = if terminal_event && advisor.kind == "outcome" {
        let mut base = advisor_terminal_base_lines(details);
        if advisor.status == "ERROR" {
            // Failure detail may carry reviewer output; the safe cause line
            // below reports the actionable error instead.
            base.retain(|line| !line.starts_with("Reason:"));
        }
        base
    } else {
        let mut base = vec![
            advisor_header(details.event, advisor.kind),
            String::new(),
            format!("Project: {}", truncate_line(details.project, 80)),
            format!(
                "Task: {} — {}",
                details.task_id,
                truncate_line(details.title, 120)
            ),
        ];
        if let Some(branch) = details.branch.filter(|b| !b.is_empty()) {
            base.push(format!("Branch: {}", truncate_line(branch, 120)));
        }
        base
    };
    if !lines.is_empty() {
        lines.push(String::new());
    }
    lines.extend(advisor_summary_lines(advisor));
    let head = lines.join("\n");

    let action = advisor_action_line(advisor);
    let reference = format!("Details: factory show {}", details.task_id);
    let mut tail_lines = Vec::new();
    if let Some(action) = action {
        tail_lines.push(action);
    }
    tail_lines.push(reference);
    let tail = tail_lines.join("\n");

    let finding_lines: Vec<String> = advisor
        .findings
        .iter()
        .map(|finding| {
            let statement = truncate_line(&finding.statement, 160);
            match finding
                .location
                .as_deref()
                .map(str::trim)
                .filter(|location| !location.is_empty())
            {
                Some(location) => format!(
                    "- {} [{}]: {}",
                    finding.id,
                    truncate_line(location, 80),
                    statement
                ),
                None => format!("- {}: {}", finding.id, statement),
            }
        })
        .collect();

    let max = MAX_TELEGRAM_MESSAGE_CHARS;
    let tail_chars = tail.chars().count();
    let mut message = head;
    if !finding_lines.is_empty() {
        let mut section = String::from("\nOpen findings:");
        let mut included = 0usize;
        for line in &finding_lines {
            let projected = message.chars().count()
                + section.chars().count()
                + 1
                + line.chars().count()
                + 1
                + tail_chars;
            // Reserve room for an omitted-count line when more may follow.
            if projected + 96 <= max {
                section.push('\n');
                section.push_str(line);
                included += 1;
            } else {
                break;
            }
        }
        if included > 0 {
            message.push_str(&section);
        }
        let omitted = finding_lines.len().saturating_sub(included);
        if omitted > 0 {
            let expanded = format!(
                "\nOpen findings omitted: {omitted} of {} (showing {included}). Run `factory show {}` for full details.",
                finding_lines.len(),
                details.task_id
            );
            let line = if message.chars().count() + expanded.chars().count() + 1 + tail_chars <= max
            {
                expanded
            } else {
                format!(
                    "\nOpen findings omitted: {omitted} of {}.",
                    finding_lines.len()
                )
            };
            message.push_str(&line);
        }
    }
    message.push('\n');
    message.push_str(&tail);
    bound_advisor_message(message, details.task_id, max)
}

/// Resolve the Telegram bot token through the configured backend. Errors are
/// sanitized diagnostics naming the credential without its value.
pub(crate) fn resolve_telegram_token(
    config: &MachineConfig,
    credentials: &dyn CredentialStore,
    get_env: &dyn Fn(&str) -> Option<String>,
) -> std::result::Result<String, String> {
    if config.secrets.is_env() {
        match secrets::resolve_one_secret(
            &config.secrets,
            TELEGRAM_TOKEN_ENV_NAME,
            credentials,
            get_env,
        ) {
            Ok(Some(token)) if !token.trim().is_empty() => Ok(token),
            Ok(_) => Err(format!(
                "credential '{TELEGRAM_TOKEN_ENV_NAME}' is not available in the process environment or configured secrets env file; add {TELEGRAM_TOKEN_ENV_NAME} to secrets.env_file or export it"
            )),
            Err(e) => Err(format!(
                "credential '{TELEGRAM_TOKEN_ENV_NAME}' is unavailable: {e}"
            )),
        }
    } else {
        match credentials.get(TELEGRAM_SECRET_NAME) {
            Ok(Some(token)) if !token.trim().is_empty() => Ok(token),
            Ok(_) => Err(format!(
                "secret '{TELEGRAM_SECRET_NAME}' is not available in native credential storage; run `factory secrets set {TELEGRAM_SECRET_NAME}`"
            )),
            Err(e) => Err(format!(
                "credential '{TELEGRAM_SECRET_NAME}' is unavailable: {e}"
            )),
        }
    }
}

/// Dispatcher polling the transactional outbox and delivering due Telegram
/// messages. Runs inside the background worker when Telegram is enabled.
pub struct Dispatcher {
    store: Store,
    credentials: Arc<dyn CredentialStore>,
    sender: Arc<dyn TelegramSender>,
    config_path: Option<PathBuf>,
    env_provider: Option<Arc<dyn Fn(&str) -> Option<String> + Send + Sync>>,
    poll_interval: Duration,
    backoff_base: Duration,
    warned_missing: bool,
}

impl Dispatcher {
    pub fn new(store: Store) -> Self {
        Self::with_dependencies(
            store,
            Arc::new(NativeCredentialStore),
            Arc::new(HttpTelegramSender::new()),
        )
    }

    pub fn with_dependencies(
        store: Store,
        credentials: Arc<dyn CredentialStore>,
        sender: Arc<dyn TelegramSender>,
    ) -> Self {
        let backoff_base = std::env::var("FACTORY_TELEGRAM_BACKOFF_BASE_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|v| *v > 0)
            .map(Duration::from_millis)
            .unwrap_or_else(|| Duration::from_secs(1));
        Self {
            store: store.clone(),
            credentials,
            sender,
            config_path: store.machine_config_path().map(PathBuf::from),
            env_provider: None,
            poll_interval: Duration::from_secs(1),
            backoff_base,
            warned_missing: false,
        }
    }

    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    pub fn with_backoff_base(mut self, base: Duration) -> Self {
        self.backoff_base = base;
        self
    }

    /// Test/alternate machine configuration path; defaults to FACTORY_HOME.
    pub fn with_config_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.config_path = Some(path.into());
        self
    }

    pub(crate) fn notification_config(&self) -> Result<MachineConfig> {
        match &self.config_path {
            Some(path) => MachineConfig::load_runtime_from(path),
            None => MachineConfig::load_runtime(),
        }
    }

    /// Test/alternate process-environment lookup for the env backend.
    pub fn with_env_provider(
        mut self,
        provider: Arc<dyn Fn(&str) -> Option<String> + Send + Sync>,
    ) -> Self {
        self.env_provider = Some(provider);
        self
    }

    fn backoff_delay(&self, attempt: i64) -> Duration {
        let shift = (attempt.saturating_sub(1)).clamp(0, 10) as u32;
        let factor = 1u32 << shift;
        self.backoff_base
            .checked_mul(factor)
            .unwrap_or_else(|| Duration::from_secs(3600))
    }

    /// Run until shutdown, delivering due notifications on every tick.
    pub async fn run(
        mut self,
        mut shutdown: tokio::sync::broadcast::Receiver<()>,
    ) -> Result<()> {
        loop {
            if let Err(e) = self.tick().await {
                tracing::warn!("notification dispatcher error: {e}");
            }
            tokio::select! {
                _ = tokio::time::sleep(self.poll_interval) => {}
                _ = shutdown.recv() => {
                    tracing::info!("notification dispatcher shutting down");
                    return Ok(());
                }
            }
        }
    }

    /// Process all currently due notifications once.
    pub async fn tick(&mut self) -> Result<()> {
        let loaded = match &self.config_path {
            Some(path) => MachineConfig::load_runtime_from(path),
            None => MachineConfig::load_runtime(),
        };
        let config = match loaded {
            Ok(config) => config,
            Err(e) => {
                tracing::warn!("cannot load notification configuration: {e}");
                return Ok(());
            }
        };
        let telegram = &config.notifications.telegram;
        if !telegram.enabled {
            return Ok(());
        }

        let now = crate::storage::now_iso_millis();
        let due = self.store.due_notifications(&now, 50).await?;
        if due.is_empty() {
            return Ok(());
        }

        let chat_id = match telegram
            .chat_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(chat_id) => chat_id.to_string(),
            None => {
                if !self.warned_missing {
                    tracing::warn!(
                        "telegram notifications are enabled but chat_id is missing; skipping delivery"
                    );
                    self.warned_missing = true;
                }
                return Ok(());
            }
        };

        let token = match &self.env_provider {
            Some(provider) => {
                resolve_telegram_token(&config, self.credentials.as_ref(), provider.as_ref())
            }
            None => resolve_telegram_token(
                &config,
                self.credentials.as_ref(),
                &secrets::system_env,
            ),
        };
        let token = match token {
            Ok(token) => token,
            Err(message) => {
                if !self.warned_missing {
                    tracing::warn!(
                        "telegram notifications are enabled but {message}; skipping delivery"
                    );
                    self.warned_missing = true;
                }
                return Ok(());
            }
        };
        self.warned_missing = false;

        for notification in due {
            let attempt = notification.attempts + 1;
            let outgoing = sanitize_token(&notification.message, &token);
            match self
                .sender
                .send_message(&token, &chat_id, &outgoing)
                .await
            {
                Ok(()) => {
                    if let Err(e) = self
                        .store
                        .complete_notification(notification.id, attempt)
                        .await
                    {
                        tracing::warn!(
                            "failed to record delivery of notification {}: {e}",
                            notification.id
                        );
                    }
                }
                Err(err) => {
                    if attempt >= MAX_DELIVERY_ATTEMPTS {
                        tracing::warn!(
                            "notification {} failed after {} attempts: {}",
                            notification.id,
                            attempt,
                            err.message
                        );
                        if let Err(e) = self
                            .store
                            .fail_notification(
                                notification.id,
                                attempt,
                                None,
                                &err.message,
                            )
                            .await
                        {
                            tracing::warn!(
                                "failed to record terminal failure of notification {}: {e}",
                                notification.id
                            );
                        }
                    } else {
                        let delay = match err.retry_after_secs {
                            Some(seconds) => Duration::from_secs(seconds.max(1)),
                            None => self.backoff_delay(attempt),
                        };
                        let next = crate::storage::now_iso_millis_plus(delay);
                        if let Some(seconds) = err.retry_after_secs {
                            tracing::warn!(
                                "notification {} rate limited by Telegram; retrying after {}s: {}",
                                notification.id,
                                seconds.max(1),
                                err.message
                            );
                        } else {
                            tracing::warn!(
                                "notification {} delivery failed on attempt {}; retrying in {}s: {}",
                                notification.id,
                                attempt,
                                delay.as_secs(),
                                err.message
                            );
                        }
                        if let Err(e) = self
                            .store
                            .fail_notification(
                                notification.id,
                                attempt,
                                Some(&next),
                                &err.message,
                            )
                            .await
                        {
                            tracing::warn!(
                                "failed to schedule retry for notification {}: {e}",
                                notification.id
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// Send a standalone test message without touching task state or the outbox.
pub async fn run_test_notification(
    credentials: &dyn CredentialStore,
    sender: &dyn TelegramSender,
) -> Result<String> {
    let config = MachineConfig::load_runtime()?;
    run_test_notification_with_config(&config, credentials, sender).await
}

/// Send a test notification against an explicit loaded configuration.
pub async fn run_test_notification_with_config(
    config: &MachineConfig,
    credentials: &dyn CredentialStore,
    sender: &dyn TelegramSender,
) -> Result<String> {
    run_test_notification_with_config_and_env(
        config,
        credentials,
        sender,
        &secrets::system_env,
    )
    .await
}

/// Send a test notification against an explicit configuration using an
/// explicit process-environment lookup for the env backend.
pub async fn run_test_notification_with_config_and_env(
    config: &MachineConfig,
    credentials: &dyn CredentialStore,
    sender: &dyn TelegramSender,
    get_env: &dyn Fn(&str) -> Option<String>,
) -> Result<String> {
    let telegram = &config.notifications.telegram;
    if !telegram.enabled {
        return Err(FactoryError::user("telegram notifications are disabled"));
    }
    let chat_id = telegram
        .chat_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            FactoryError::user(
                "telegram notifications are enabled but chat_id is missing or empty",
            )
        })?;
    let token = resolve_telegram_token(config, credentials, get_env)
        .map_err(|message| FactoryError::user(format!("telegram notification test failed: {message}")))?;
    sender
        .send_message(&token, chat_id, TEST_MESSAGE)
        .await
        .map_err(|e| {
            FactoryError::user(format!(
                "telegram notification test failed: {}",
                sanitize_token(&e.message, &token)
            ))
        })?;
    Ok(chat_id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_and_message_formatting() {
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(32), "32s");
        assert_eq!(format_duration(272), "4m 32s");
        assert_eq!(format_duration(3661), "1h 1m 1s");

        let details = NotificationDetails {
            event: "completed",
            project: "hcf",
            task_id: "TASK-042",
            title: "Add Telegram integration",
            branch: Some("factory/TASK-042-add-telegram-integration"),
            duration_secs: Some(272),
            commit: Some("a3f82bc"),
            failure_stage: None,
            failure_reason: None,
        };
        let message = format_message(&details);
        assert!(message.contains("Task completed"));
        assert!(message.contains("Project: hcf"));
        assert!(message.contains("TASK-042"));
        assert!(message.contains("Add Telegram integration"));
        assert!(message.contains("Duration: 4m 32s"));
        assert!(message.contains("Commit: a3f82bc"));
    }

    #[test]
    fn failure_message_includes_stage_and_concise_reason() {
        let details = NotificationDetails {
            event: "failed",
            project: "hcf",
            task_id: "TASK-007",
            title: "Failing task",
            branch: Some("factory/TASK-007-failing-task"),
            duration_secs: Some(12),
            commit: None,
            failure_stage: Some("validation"),
            failure_reason: Some("validation failed: 'cargo test' (exit Some(1))"),
        };
        let message = format_message(&details);
        assert!(message.contains("Task failed"));
        assert!(message.contains("Stage: validation"));
        assert!(message.contains("Reason: validation failed: 'cargo test' (exit Some(1))"));
    }

    #[test]
    fn token_is_scrubbed_from_errors() {
        let scrubbed = sanitize_token(
            "request failed for https://api.telegram.org/bot123:secret/sendMessage",
            "123:secret",
        );
        assert!(!scrubbed.contains("123:secret"));
        assert!(scrubbed.contains("[redacted]"));
    }
}
