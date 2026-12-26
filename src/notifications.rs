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

pub fn format_message(details: &NotificationDetails<'_>) -> String {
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
        other => return format!("Task update: {other}"),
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
    lines.join("\n")
}

/// Resolve the Telegram bot token through the configured backend. Errors are
/// sanitized diagnostics naming the credential without its value.
fn resolve_telegram_token(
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
            match self
                .sender
                .send_message(&token, &chat_id, &notification.message)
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
