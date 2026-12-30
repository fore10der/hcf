//! Bounded, ordered, durably-batched task log reporter.
//!
//! Producers enqueue streaming chunks or structured events over a bounded
//! channel. A single consumer applies stateful secret redaction, assigns
//! monotonically increasing per-task sequence numbers, batches events, and
//! persists them to SQLite with retry and completion flushing.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::error::{FactoryError, Result};
use crate::log_event::{LogEvent, LogKind, LogRole};
use crate::storage::{now_iso_millis, Store};
use crate::task_log::{redact_text, StreamRedactor};

const CHANNEL_CAPACITY: usize = 256;
const BATCH_MAX_EVENTS: usize = 100;
const FLUSH_INTERVAL: Duration = Duration::from_millis(100);
const PERSIST_RETRIES: usize = 5;

#[derive(Debug, Clone, Copy, Default)]
struct LogContext {
    role: Option<LogRole>,
    run: Option<u32>,
    round: Option<u32>,
    attempt: Option<u32>,
}

enum ReporterMessage {
    Stream {
        kind: LogKind,
        stream: Option<String>,
        bytes: Vec<u8>,
        context: LogContext,
    },
    Event {
        kind: LogKind,
        stream: Option<String>,
        payload: Value,
        context: LogContext,
    },
    FinishStream {
        kind: LogKind,
        stream: Option<String>,
        context: LogContext,
    },
    Flush {
        ack: oneshot::Sender<Result<()>>,
    },
    Finish {
        ack: oneshot::Sender<Result<()>>,
        context: LogContext,
    },
}

/// Restores the previous log scope when dropped.
pub struct LogScopeGuard<'a> {
    context: &'a Mutex<LogContext>,
    previous: LogContext,
}

impl Drop for LogScopeGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.context.lock() {
            guard.role = self.previous.role;
            guard.run = self.previous.run;
            guard.round = self.previous.round;
        }
    }
}

/// Shared producer handle for one task's structured log stream.
pub struct LogReporter {
    task_id: String,
    tx: mpsc::Sender<ReporterMessage>,
    secrets: Arc<RwLock<Vec<String>>>,
    attempt: Arc<AtomicU32>,
    context: Arc<Mutex<LogContext>>,
    error: Arc<Mutex<Option<String>>>,
    join: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl LogReporter {
    /// Start a reporter for `task_id`, continuing sequence numbers from the
    /// highest already-persisted event.
    pub async fn start(store: Store, task_id: &str) -> Result<Arc<Self>> {
        Self::start_with_generation(store, task_id, None).await
    }

    /// Start a reporter bound to the claiming execution generation so stale
    /// pipelines cannot append events to a newer execution (R8).
    pub async fn start_owned(
        store: Store,
        task_id: &str,
        claim_generation: i64,
    ) -> Result<Arc<Self>> {
        Self::start_with_generation(store, task_id, Some(claim_generation)).await
    }

    async fn start_with_generation(
        store: Store,
        task_id: &str,
        claim_generation: Option<i64>,
    ) -> Result<Arc<Self>> {
        let next_seq = store.max_log_seq(task_id).await? + 1;
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let secrets = Arc::new(RwLock::new(Vec::new()));
        let attempt = Arc::new(AtomicU32::new(0));
        let context = Arc::new(Mutex::new(LogContext::default()));
        let error = Arc::new(Mutex::new(None));
        let consumer = Consumer {
            store,
            task_id: task_id.to_string(),
            next_seq,
            batch: Vec::new(),
            redactors: HashMap::new(),
            secrets: secrets.clone(),
            error: error.clone(),
            claim_generation,
        };
        let handle = tokio::spawn(consumer.run(rx));
        Ok(Arc::new(Self {
            task_id: task_id.to_string(),
            tx,
            secrets,
            attempt,
            context,
            error,
            join: Mutex::new(Some(handle)),
        }))
    }

    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    /// Install resolved machine secrets used to redact every persisted event.
    /// Called before executor spawn and retained for validation output.
    pub fn set_secrets(&self, values: &[String]) {
        if let Ok(mut guard) = self.secrets.write() {
            *guard = values.to_vec();
        }
    }

    /// Associate subsequent events with an execution attempt.
    pub fn set_attempt(&self, attempt: u32) {
        self.attempt.store(attempt, Ordering::SeqCst);
        if let Ok(mut guard) = self.context.lock() {
            guard.attempt = (attempt > 0).then_some(attempt);
        }
    }

    fn current_context(&self) -> LogContext {
        self.context
            .lock()
            .map(|guard| *guard)
            .unwrap_or_default()
    }

    /// Set the role/run/round scope applied to subsequently enqueued events.
    pub fn set_scope(&self, role: Option<LogRole>, run: Option<u32>, round: Option<u32>) {
        if let Ok(mut guard) = self.context.lock() {
            let attempt = guard.attempt;
            *guard = LogContext {
                role,
                run,
                round,
                attempt,
            };
        }
    }

    /// Apply a temporary log scope, restoring the previous scope on drop.
    pub fn enter_scope(
        &self,
        role: Option<LogRole>,
        run: Option<u32>,
        round: Option<u32>,
    ) -> LogScopeGuard<'_> {
        let previous = self.current_context();
        self.set_scope(role, run, round);
        LogScopeGuard {
            context: self.context.as_ref(),
            previous,
        }
    }

    pub(crate) fn secret_values(&self) -> Vec<String> {
        self.secrets
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    pub(crate) fn redact_value(&self, value: &Value) -> Value {
        redact_value_with(&self.secret_values(), value)
    }

    /// Redact resolved secrets from a complete text fragment using the same
    /// secret set applied to persisted events.
    pub fn redact_text(&self, text: &str) -> String {
        let secrets = self
            .secrets
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        redact_text(secrets.iter().map(String::as_str), text)
    }

    pub fn current_attempt(&self) -> Option<u32> {
        let value = self.attempt.load(Ordering::SeqCst);
        (value > 0).then_some(value)
    }

    /// Enqueue a structured event payload.
    pub async fn emit(&self, kind: LogKind, stream: Option<&str>, payload: Value) -> Result<()> {
        self.send(ReporterMessage::Event {
            kind,
            stream: stream.map(str::to_string),
            payload,
            context: self.current_context(),
        })
        .await
    }

    /// Enqueue a structured event with an explicit role/run/round scope
    /// without changing the reporter's current scope.
    pub async fn emit_scoped(
        &self,
        kind: LogKind,
        stream: Option<&str>,
        payload: Value,
        role: Option<LogRole>,
        run: Option<u32>,
        round: Option<u32>,
    ) -> Result<()> {
        self.send(ReporterMessage::Event {
            kind,
            stream: stream.map(str::to_string),
            payload,
            context: LogContext {
                role,
                run,
                round,
                attempt: self.current_context().attempt,
            },
        })
        .await
    }

    /// Enqueue a raw streaming chunk for stateful cross-chunk redaction.
    pub async fn stream(&self, kind: LogKind, stream: Option<&str>, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.send(ReporterMessage::Stream {
            kind,
            stream: stream.map(str::to_string),
            bytes: bytes.to_vec(),
            context: self.current_context(),
        })
        .await
    }

    /// Flush any held-back bytes for a stream at the end of its lifetime.
    pub async fn finish_stream(&self, kind: LogKind, stream: Option<&str>) -> Result<()> {
        self.send(ReporterMessage::FinishStream {
            kind,
            stream: stream.map(str::to_string),
            context: self.current_context(),
        })
        .await
    }

    /// Barrier: persist every previously enqueued event.
    pub async fn flush(&self) -> Result<()> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.send(ReporterMessage::Flush { ack: ack_tx }).await?;
        ack_rx
            .await
            .map_err(|_| self.closed_error())?
    }

    /// Flush all pending events and stop the reporter. Idempotent.
    pub async fn finish(&self) -> Result<()> {
        let handle = match self.join.lock() {
            Ok(mut guard) => guard.take(),
            Err(_) => None,
        };
        let Some(handle) = handle else {
            return self.recorded_error();
        };
        let (ack_tx, ack_rx) = oneshot::channel();
        let message = ReporterMessage::Finish {
            ack: ack_tx,
            context: self.current_context(),
        };
        if let Err(e) = self.send(message).await {
            let _ = handle.await;
            return Err(e);
        }
        let result = ack_rx.await.map_err(|_| self.closed_error())?;
        if let Err(e) = handle.await {
            return Err(FactoryError::user(format!(
                "task log persistence task failed: {e}"
            )));
        }
        result
    }

    fn recorded_error(&self) -> Result<()> {
        match self.error.lock().ok().and_then(|guard| guard.clone()) {
            Some(message) => Err(FactoryError::user(message)),
            None => Ok(()),
        }
    }

    fn closed_error(&self) -> FactoryError {
        match self.error.lock().ok().and_then(|guard| guard.clone()) {
            Some(message) => FactoryError::user(message),
            None => FactoryError::user("task log reporter stopped unexpectedly"),
        }
    }

    async fn send(&self, message: ReporterMessage) -> Result<()> {
        self.tx.send(message).await.map_err(|_| self.closed_error())
    }
}

struct Consumer {
    store: Store,
    task_id: String,
    next_seq: i64,
    batch: Vec<LogEvent>,
    redactors: HashMap<(LogKind, String), StreamRedactor>,
    secrets: Arc<RwLock<Vec<String>>>,
    error: Arc<Mutex<Option<String>>>,
    claim_generation: Option<i64>,
}

impl Consumer {
    async fn run(mut self, mut rx: mpsc::Receiver<ReporterMessage>) {
        let mut ticker = tokio::time::interval(FLUSH_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                message = rx.recv() => {
                    let Some(message) = message else {
                        let _ = self.flush_batch().await;
                        return;
                    };
                    match message {
                        ReporterMessage::Stream { kind, stream, bytes, context } => {
                            self.push_stream(kind, stream, &bytes, context);
                        }
                        ReporterMessage::Event { kind, stream, payload, context } => {
                            let payload = self.redact_value(&payload);
                            self.push_event(kind, stream, payload, context);
                        }
                        ReporterMessage::FinishStream { kind, stream, context } => {
                            self.finish_stream(kind, stream.as_deref(), context);
                        }
                        ReporterMessage::Flush { ack } => {
                            let result = self.flush_batch().await;
                            let _ = ack.send(result);
                        }
                        ReporterMessage::Finish { ack, context } => {
                            self.finish_all_streams(context);
                            let result = self.flush_batch().await;
                            let _ = ack.send(result);
                            return;
                        }
                    }
                    if self.batch.len() >= BATCH_MAX_EVENTS {
                        let _ = self.flush_batch().await;
                    }
                }
                _ = ticker.tick() => {
                    let _ = self.flush_batch().await;
                }
            }
        }
    }

    fn secret_values(&self) -> Vec<String> {
        self.secrets
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    fn push_event(
        &mut self,
        kind: LogKind,
        stream: Option<String>,
        payload: Value,
        context: LogContext,
    ) {
        let attempt = context.attempt;
        let event = LogEvent {
            task_id: self.task_id.clone(),
            seq: self.next_seq,
            attempt,
            role: context.role,
            run: context.run,
            round: context.round,
            timestamp: Some(now_iso_millis()),
            kind,
            stream,
            payload,
        };
        self.next_seq += 1;
        self.batch.push(event);
    }

    fn push_stream(
        &mut self,
        kind: LogKind,
        stream: Option<String>,
        bytes: &[u8],
        context: LogContext,
    ) {
        let key = (kind, stream.clone().unwrap_or_default());
        if !self.redactors.contains_key(&key) {
            let secrets = self.secret_values();
            let redactor = StreamRedactor::new(secrets.iter().map(String::as_str));
            self.redactors.insert(key.clone(), redactor);
        }
        let redacted = match self.redactors.get_mut(&key) {
            Some(redactor) => redactor.push(bytes),
            None => return,
        };
        if !redacted.is_empty() {
            let text = String::from_utf8_lossy(&redacted).into_owned();
            self.push_event(
                kind,
                stream,
                serde_json::json!({ "text": text }),
                context,
            );
        }
    }

    fn finish_stream(&mut self, kind: LogKind, stream: Option<&str>, context: LogContext) {
        let key = (kind, stream.unwrap_or_default().to_string());
        let Some(mut redactor) = self.redactors.remove(&key) else {
            return;
        };
        let redacted = redactor.finish();
        if !redacted.is_empty() {
            let text = String::from_utf8_lossy(&redacted).into_owned();
            self.push_event(
                kind,
                stream.map(str::to_string),
                serde_json::json!({ "text": text }),
                context,
            );
        }
    }

    fn finish_all_streams(&mut self, context: LogContext) {
        let keys: Vec<(LogKind, String)> = self.redactors.keys().cloned().collect();
        for key in keys {
            let Some(mut redactor) = self.redactors.remove(&key) else {
                continue;
            };
            let redacted = redactor.finish();
            if !redacted.is_empty() {
                let text = String::from_utf8_lossy(&redacted).into_owned();
                let (kind, stream) = key;
                let stream = if stream.is_empty() { None } else { Some(stream) };
                self.push_event(kind, stream, serde_json::json!({ "text": text }), context);
            }
        }
    }

    fn redact_value(&self, value: &Value) -> Value {
        let secrets = self.secret_values();
        redact_value_with(&secrets, value)
    }

    async fn flush_batch(&mut self) -> Result<()> {
        if self.batch.is_empty() {
            return self.recorded_error();
        }
        let batch = std::mem::take(&mut self.batch);
        let mut last_error = None;
        for attempt in 0..PERSIST_RETRIES {
            let persisted = match self.claim_generation {
                Some(claim_generation) => {
                    self.store
                        .append_log_events_for_execution(&batch, claim_generation)
                        .await
                }
                None => {
                    self.store
                        .append_log_events_for_existing_task(&batch)
                        .await
                }
            };
            match persisted {
                Ok(()) => return self.recorded_error(),
                Err(e) => {
                    last_error = Some(e.to_string());
                    if attempt + 1 < PERSIST_RETRIES {
                        let delay = Duration::from_millis(25 * (1u64 << attempt));
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }
        let message = format!(
            "task log persistence failed after {PERSIST_RETRIES} attempts: {}",
            last_error.unwrap_or_else(|| "unknown error".to_string())
        );
        tracing::error!("{message}");
        if let Ok(mut guard) = self.error.lock() {
            if guard.is_none() {
                *guard = Some(message.clone());
            }
        }
        Err(FactoryError::user(message))
    }

    fn recorded_error(&self) -> Result<()> {
        match self.error.lock().ok().and_then(|guard| guard.clone()) {
            Some(message) => Err(FactoryError::user(message)),
            None => Ok(()),
        }
    }
}

fn redact_value_with(secrets: &[String], value: &Value) -> Value {
    if secrets.is_empty() {
        return value.clone();
    }
    match value {
        Value::String(text) => Value::String(redact_text(secrets.iter().map(String::as_str), text)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| redact_value_with(secrets, item))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), redact_value_with(secrets, item)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_event::LogQuery;
    use crate::storage::NewTask;

    async fn seed_store(tmp: &tempfile::TempDir) -> Store {
        let store = Store::open(&tmp.path().join("factory.db"))
            .await
            .unwrap();
        store
            .register_project("p", "/tmp/repo", "p", "main")
            .await
            .unwrap();
        store
            .insert_task(&NewTask {
                id: "TASK-001".into(),
                project_id: "p".into(),
                title: "t".into(),
                specification: "s".into(),
            })
            .await
            .unwrap();
        store
    }

    #[tokio::test]
    async fn sequences_batches_and_redacts_across_chunks() {
        let tmp = tempfile::tempdir().unwrap();
        let store = seed_store(&tmp).await;
        let reporter = LogReporter::start(store.clone(), "TASK-001").await.unwrap();
        reporter.set_secrets(&["secret-value".to_string()]);
        reporter.set_attempt(1);
        reporter
            .stream(LogKind::GenericOutput, Some("stdout"), b"before secret-")
            .await
            .unwrap();
        reporter
            .stream(LogKind::GenericOutput, Some("stdout"), b"value after")
            .await
            .unwrap();
        reporter
            .emit(
                LogKind::ToolStarted,
                None,
                serde_json::json!({"tool":"read","arguments":{"token":"secret-value"}}),
            )
            .await
            .unwrap();
        reporter.finish().await.unwrap();

        let events = store
            .query_task_logs("TASK-001", &LogQuery::default())
            .await
            .unwrap();
        let text: String = events
            .iter()
            .filter(|e| e.kind == LogKind::GenericOutput)
            .filter_map(|e| e.payload.get("text").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(text, "before [REDACTED] after");
        let tool = events
            .iter()
            .find(|e| e.kind == LogKind::ToolStarted)
            .expect("tool event");
        assert_eq!(tool.payload["arguments"]["token"], "[REDACTED]");
        assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), (1..=events.len() as i64).collect::<Vec<_>>());
        assert_eq!(events[0].attempt, Some(1));
    }

    #[tokio::test]
    async fn appending_again_continues_sequence_and_retry_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let store = seed_store(&tmp).await;
        let first = LogReporter::start(store.clone(), "TASK-001").await.unwrap();
        first
            .emit(LogKind::AttemptStarted, None, serde_json::json!({"attempt":1,"max_attempts":2}))
            .await
            .unwrap();
        first.finish().await.unwrap();

        let second = LogReporter::start(store.clone(), "TASK-001").await.unwrap();
        second
            .emit(LogKind::TaskFinished, None, serde_json::json!({"outcome":"SUCCEEDED"}))
            .await
            .unwrap();
        second.finish().await.unwrap();

        let events = store
            .query_task_logs("TASK-001", &LogQuery::default())
            .await
            .unwrap();
        assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2]);

        // Retry of an accepted batch with the same sequence numbers does not duplicate.
        store.append_log_events(&events).await.unwrap();
        let again = store
            .query_task_logs("TASK-001", &LogQuery::default())
            .await
            .unwrap();
        assert_eq!(again.len(), 2);
    }
}
