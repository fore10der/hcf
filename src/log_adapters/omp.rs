//! Adapter for OMP's line-delimited JSON print-mode event stream.
//!
//! Handles streamed message deltas and completed-message events without
//! duplicating content, captures full tool calls/results/errors with
//! correlation identifiers, persists thinking separately from ordinary
//! messages, and feeds the bounded redacted preview.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use serde_json::{json, Value};

use crate::config::LoggingSection;
use crate::error::Result;
use crate::log_event::LogKind;
use crate::log_reporter::LogReporter;
use crate::task_log::{CapturedOutput, OutputPreview};

pub struct OmpAdapter {
    reporter: std::sync::Arc<LogReporter>,
    logging: LoggingSection,
    preview: OutputPreview,
    line_buf: Vec<u8>,
    tool_starts: HashMap<String, Instant>,
    emitted_tool_results: HashSet<String>,
    streamed_text_indices: HashSet<usize>,
    streamed_thinking_indices: HashSet<usize>,
}

impl OmpAdapter {
    pub fn new<'a>(
        reporter: std::sync::Arc<LogReporter>,
        logging: LoggingSection,
        secret_values: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        Self {
            reporter,
            logging,
            preview: OutputPreview::new(secret_values),
            line_buf: Vec::new(),
            tool_starts: HashMap::new(),
            emitted_tool_results: HashSet::new(),
            streamed_text_indices: HashSet::new(),
            streamed_thinking_indices: HashSet::new(),
        }
    }

    /// Feed raw stdout bytes; complete lines are parsed incrementally.
    pub async fn feed_stdout(&mut self, bytes: &[u8]) -> Result<()> {
        self.line_buf.extend_from_slice(bytes);
        while let Some(pos) = self.line_buf.iter().position(|b| *b == b'\n') {
            let mut line: Vec<u8> = self.line_buf.drain(..=pos).collect();
            if line.ends_with(b"\n") {
                line.pop();
            }
            if line.ends_with(b"\r") {
                line.pop();
            }
            self.process_line(&line).await?;
        }
        Ok(())
    }

    /// Feed raw stderr bytes as generic output for the same run.
    pub async fn feed_stderr(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.preview.feed(bytes);
        self.reporter
            .stream(LogKind::GenericOutput, Some("stderr"), bytes)
            .await
    }

    /// Flush any partial line, held-back redaction bytes and return the
    /// bounded redacted preview.
    pub async fn finish(mut self) -> Result<CapturedOutput> {
        if !self.line_buf.is_empty() {
            let line = std::mem::take(&mut self.line_buf);
            self.process_line(&line).await?;
        }
        self.reporter
            .finish_stream(LogKind::AgentMessage, None)
            .await?;
        self.reporter
            .finish_stream(LogKind::AgentThinking, None)
            .await?;
        self.reporter
            .finish_stream(LogKind::GenericOutput, Some("stdout"))
            .await?;
        self.reporter
            .finish_stream(LogKind::GenericOutput, Some("stderr"))
            .await?;
        Ok(self.preview.finish())
    }

    async fn process_line(&mut self, line: &[u8]) -> Result<()> {
        let text = String::from_utf8_lossy(line);
        if text.trim().is_empty() {
            return Ok(());
        }
        match serde_json::from_str::<Value>(&text) {
            Ok(value) if value.is_object() && value.get("type").and_then(Value::as_str).is_some() => {
                self.handle_event(&value).await
            }
            _ => {
                let mut raw = line.to_vec();
                raw.push(b'\n');
                self.preview.feed(&raw);
                self.reporter
                    .stream(LogKind::GenericOutput, Some("stdout"), &raw)
                    .await
            }
        }
    }

    async fn handle_event(&mut self, value: &Value) -> Result<()> {
        let event_type = value.get("type").and_then(Value::as_str).unwrap_or("");
        match event_type {
            "message_start" => {
                if let Some(message) = value.get("message") {
                    if message.get("role").and_then(Value::as_str) == Some("assistant") {
                        self.streamed_text_indices.clear();
                        self.streamed_thinking_indices.clear();
                    }
                }
                Ok(())
            }
            "message_update" => self.handle_message_update(value).await,
            "message_end" => self.handle_message_end(value).await,
            "tool_execution_start" => self.handle_tool_start(value).await,
            "tool_execution_end" => self.handle_tool_end(value).await,
            _ => Ok(()),
        }
    }

    async fn handle_message_update(&mut self, value: &Value) -> Result<()> {
        let Some(update) = value.get("assistantMessageEvent") else {
            return Ok(());
        };
        let update_type = update.get("type").and_then(Value::as_str).unwrap_or("");
        let index = update
            .get("contentIndex")
            .and_then(Value::as_u64)
            .map(|v| v as usize);
        match update_type {
            "text_delta" => {
                let Some(delta) = update.get("delta").and_then(Value::as_str) else {
                    return Ok(());
                };
                if delta.is_empty() {
                    return Ok(());
                }
                if let Some(index) = index {
                    self.streamed_text_indices.insert(index);
                }
                self.preview.feed(delta.as_bytes());
                self.reporter
                    .stream(LogKind::AgentMessage, None, delta.as_bytes())
                    .await
            }
            "thinking_delta" => {
                if !self.logging.thoughts {
                    return Ok(());
                }
                let Some(delta) = update.get("delta").and_then(Value::as_str) else {
                    return Ok(());
                };
                if delta.is_empty() {
                    return Ok(());
                }
                if let Some(index) = index {
                    self.streamed_thinking_indices.insert(index);
                }
                self.reporter
                    .stream(LogKind::AgentThinking, None, delta.as_bytes())
                    .await
            }
            "text_end" => {
                self.reporter
                    .finish_stream(LogKind::AgentMessage, None)
                    .await
            }
            "thinking_end" => {
                if self.logging.thoughts {
                    self.reporter
                        .finish_stream(LogKind::AgentThinking, None)
                        .await
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        }
    }

    async fn handle_message_end(&mut self, value: &Value) -> Result<()> {
        let Some(message) = value.get("message") else {
            return Ok(());
        };
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        match role {
            "assistant" => {
                self.reporter
                    .finish_stream(LogKind::AgentMessage, None)
                    .await?;
                self.reporter
                    .finish_stream(LogKind::AgentThinking, None)
                    .await?;
                if let Some(content) = message.get("content").and_then(Value::as_array) {
                    for (index, block) in content.iter().enumerate() {
                        let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
                        match block_type {
                            "text" => {
                                if self.streamed_text_indices.contains(&index) {
                                    continue;
                                }
                                let Some(text) = block.get("text").and_then(Value::as_str) else {
                                    continue;
                                };
                                if text.is_empty() {
                                    continue;
                                }
                                self.preview.feed(text.as_bytes());
                                self.reporter
                                    .emit(
                                        LogKind::AgentMessage,
                                        None,
                                        json!({ "text": text }),
                                    )
                                    .await?;
                            }
                            "thinking" => {
                                if !self.logging.thoughts {
                                    continue;
                                }
                                if self.streamed_thinking_indices.contains(&index) {
                                    continue;
                                }
                                let Some(thinking) =
                                    block.get("thinking").and_then(Value::as_str)
                                else {
                                    continue;
                                };
                                if thinking.is_empty() {
                                    continue;
                                }
                                self.reporter
                                    .emit(
                                        LogKind::AgentThinking,
                                        None,
                                        json!({ "text": thinking }),
                                    )
                                    .await?;
                            }
                            _ => {}
                        }
                    }
                }
                let stop_reason = message.get("stopReason").and_then(Value::as_str);
                if matches!(stop_reason, Some("error") | Some("aborted")) {
                    if let Some(error) = message.get("errorMessage").and_then(Value::as_str) {
                        if !error.is_empty() {
                            let line = format!("{error}\n");
                            self.preview.feed(line.as_bytes());
                            self.reporter
                                .emit(
                                    LogKind::GenericOutput,
                                    Some("stderr"),
                                    json!({ "text": line }),
                                )
                                .await?;
                        }
                    }
                }
                self.streamed_text_indices.clear();
                self.streamed_thinking_indices.clear();
                Ok(())
            }
            "toolResult" => self.handle_tool_result_message(message).await,
            _ => Ok(()),
        }
    }

    async fn handle_tool_start(&mut self, value: &Value) -> Result<()> {
        let tool_call_id = value
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let tool_name = value
            .get("toolName")
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_string();
        let key = tool_call_id
            .clone()
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| tool_name.clone());
        self.tool_starts.insert(key, Instant::now());
        let args = value.get("args").cloned().unwrap_or(Value::Null);
        let args_text = serde_json::to_string(&args).unwrap_or_default();
        self.preview.feed(args_text.as_bytes());
        if !self.logging.tools {
            return Ok(());
        }
        let mut payload = json!({
            "tool": tool_name,
            "arguments": args,
        });
        if let Some(id) = &tool_call_id {
            payload["tool_call_id"] = json!(id);
        }
        if let Some(intent) = value.get("intent").and_then(Value::as_str) {
            payload["intent"] = json!(intent);
        }
        self.reporter
            .emit(LogKind::ToolStarted, None, payload)
            .await
    }

    async fn handle_tool_end(&mut self, value: &Value) -> Result<()> {
        let tool_call_id = value
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(id) = &tool_call_id {
            if self.emitted_tool_results.remove(id) {
                return Ok(());
            }
        }
        let tool_name = value
            .get("toolName")
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_string();
        let key = tool_call_id
            .clone()
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| tool_name.clone());
        let duration_ms = self
            .tool_starts
            .remove(&key)
            .map(|started| started.elapsed().as_millis() as u64);
        let result = value.get("result").cloned().unwrap_or(Value::Null);
        let is_error = value
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(id) = &tool_call_id {
            self.emitted_tool_results.insert(id.clone());
        }
        let result_text = result_text(&result);
        if !result_text.is_empty() {
            self.preview.feed(result_text.as_bytes());
        } else {
            let serialized = serde_json::to_string(&result).unwrap_or_default();
            self.preview.feed(serialized.as_bytes());
        }
        if !self.logging.tools {
            return Ok(());
        }
        self.emit_tool_finish(
            tool_name,
            tool_call_id,
            result,
            is_error,
            duration_ms,
            None,
        )
        .await
    }

    /// Fallback for executors that only emit tool results as messages: used
    /// only when no matching `tool_execution_end` was observed.
    async fn handle_tool_result_message(&mut self, message: &Value) -> Result<()> {
        let tool_call_id = message
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let key = tool_call_id
            .clone()
            .filter(|id| !id.is_empty())
            .unwrap_or_default();
        let already_emitted = !key.is_empty() && self.emitted_tool_results.remove(&key);
        if already_emitted {
            return Ok(());
        }
        if !self.logging.tools {
            return Ok(());
        }
        let tool_name = message
            .get("toolName")
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_string();
        let lookup_key = if key.is_empty() {
            tool_name.clone()
        } else {
            key.clone()
        };
        let duration_ms = self
            .tool_starts
            .remove(&lookup_key)
            .map(|started| started.elapsed().as_millis() as u64);
        let result = json!({
            "content": message.get("content").cloned().unwrap_or(Value::Null),
            "details": message.get("details").cloned().unwrap_or(Value::Null),
        });
        let is_error = message
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let result_text = result_text(&result);
        if !result_text.is_empty() {
            self.preview.feed(result_text.as_bytes());
        }
        self.emit_tool_finish(
            tool_name,
            tool_call_id.clone(),
            result,
            is_error,
            duration_ms,
            None,
        )
        .await?;
        if let Some(id) = tool_call_id {
            if !id.is_empty() {
                self.emitted_tool_results.insert(id);
            }
        }
        Ok(())
    }

    async fn emit_tool_finish(
        &self,
        tool_name: String,
        tool_call_id: Option<String>,
        result: Value,
        is_error: bool,
        duration_ms: Option<u64>,
        error_override: Option<String>,
    ) -> Result<()> {
        let kind = if is_error {
            LogKind::ToolFailed
        } else {
            LogKind::ToolFinished
        };
        let mut payload = json!({ "tool": tool_name });
        if let Some(id) = &tool_call_id {
            payload["tool_call_id"] = json!(id);
        }
        if let Some(duration) = duration_ms {
            payload["duration_ms"] = json!(duration);
        }
        if is_error {
            let extracted = result_text(&result);
            let error = error_override
                .filter(|e| !e.is_empty())
                .or_else(|| (!extracted.is_empty()).then_some(extracted))
                .unwrap_or_else(|| "tool execution failed".to_string());
            payload["error"] = json!(error);
        }
        if self.logging.tool_results {
            payload["result"] = result;
        }
        self.reporter.emit(kind, None, payload).await
    }
}

/// Extract human-readable text from a complete OMP tool result.
pub fn result_text(result: &Value) -> String {
    if let Some(text) = result.as_str() {
        return text.to_string();
    }
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        let mut pieces = Vec::new();
        for block in content {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                pieces.push(text.to_string());
            }
        }
        if !pieces.is_empty() {
            return pieces.join("\n");
        }
    }
    if let Some(text) = result.get("text").and_then(Value::as_str) {
        return text.to_string();
    }
    if let Some(error) = result.get("error").and_then(Value::as_str) {
        return error.to_string();
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_event::LogQuery;
    use crate::storage::{NewTask, Store};

    async fn setup(task_id: &str) -> (tempfile::TempDir, Store, std::sync::Arc<LogReporter>) {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(&tmp.path().join("factory.db"))
            .await
            .unwrap();
        store
            .register_project("p", "/tmp/repo", "p", "main")
            .await
            .unwrap();
        store
            .insert_task(&NewTask {
                id: task_id.into(),
                project_id: "p".into(),
                title: "t".into(),
                specification: "s".into(),
            })
            .await
            .unwrap();
        let reporter = LogReporter::start(store.clone(), task_id).await.unwrap();
        (tmp, store, reporter)
    }

    async fn feed_line(adapter: &mut OmpAdapter, value: Value) -> Result<()> {
        let mut line = serde_json::to_string(&value).unwrap();
        line.push('\n');
        adapter.feed_stdout(line.as_bytes()).await
    }

    fn logging(thoughts: bool) -> LoggingSection {
        LoggingSection {
            format: crate::config::LoggingFormat::OmpJson,
            thoughts,
            tools: true,
            tool_results: true,
            validation: true,
        }
    }

    #[tokio::test]
    async fn dedups_deltas_final_messages_tools_and_redacts_secrets() {
        let (_tmp, store, reporter) = setup("TASK-001").await;
        reporter.set_secrets(&["secret-val".to_string()]);
        reporter.set_attempt(1);
        let mut adapter = OmpAdapter::new(reporter.clone(), logging(true), ["secret-val"]);

        feed_line(&mut adapter, json!({"type":"session","version":3,"id":"s1","timestamp":"t","cwd":"/tmp"})).await.unwrap();
        feed_line(&mut adapter, json!({"type":"message_start","message":{"role":"assistant","content":[],"timestamp":1}})).await.unwrap();
        feed_line(&mut adapter, json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_start","contentIndex":0}})).await.unwrap();
        feed_line(&mut adapter, json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"plan "}})).await.unwrap();
        feed_line(&mut adapter, json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"secret-val"}})).await.unwrap();
        feed_line(&mut adapter, json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":"plan secret-val"}})).await.unwrap();
        feed_line(&mut adapter, json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":1,"delta":"Hel"}})).await.unwrap();
        feed_line(&mut adapter, json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":1,"delta":"lo secret-val"}})).await.unwrap();
        feed_line(&mut adapter, json!({"type":"message_update","assistantMessageEvent":{"type":"text_end","contentIndex":1,"content":"Hello secret-val"}})).await.unwrap();
        feed_line(&mut adapter, json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"plan secret-val"},{"type":"text","text":"Hello secret-val"},{"type":"toolCall","id":"call_1","name":"read","arguments":{"path":"a"}}],"stopReason":"toolUse","timestamp":1}})).await.unwrap();

        let large = format!("{}secret-val", "X".repeat(20_000));
        feed_line(&mut adapter, json!({"type":"tool_execution_start","toolCallId":"call_1","toolName":"read","args":{"path":"a"}})).await.unwrap();
        feed_line(&mut adapter, json!({"type":"tool_execution_end","toolCallId":"call_1","toolName":"read","result":{"content":[{"type":"text","text":large}],"details":{"lines":1}},"isError":false})).await.unwrap();
        feed_line(&mut adapter, json!({"type":"message_start","message":{"role":"toolResult","toolCallId":"call_1","toolName":"read","content":[{"type":"text","text":large}],"isError":false,"timestamp":2}})).await.unwrap();
        feed_line(&mut adapter, json!({"type":"message_end","message":{"role":"toolResult","toolCallId":"call_1","toolName":"read","content":[{"type":"text","text":large}],"isError":false,"timestamp":2}})).await.unwrap();

        feed_line(&mut adapter, json!({"type":"tool_execution_start","toolCallId":"call_2","toolName":"edit","args":{"path":"b"}})).await.unwrap();
        feed_line(&mut adapter, json!({"type":"tool_execution_end","toolCallId":"call_2","toolName":"edit","result":{"content":[{"type":"text","text":"edit failed"}],"details":null},"isError":true})).await.unwrap();
        feed_line(&mut adapter, json!({"type":"message_start","message":{"role":"toolResult","toolCallId":"call_2","toolName":"edit","content":[{"type":"text","text":"edit failed"}],"isError":true,"timestamp":3}})).await.unwrap();
        feed_line(&mut adapter, json!({"type":"message_end","message":{"role":"toolResult","toolCallId":"call_2","toolName":"edit","content":[{"type":"text","text":"edit failed"}],"isError":true,"timestamp":3}})).await.unwrap();

        let captured = adapter.finish().await.unwrap();
        reporter.finish().await.unwrap();
        assert!(!captured.preview.contains("secret-val"));

        let events = store
            .query_task_logs("TASK-001", &LogQuery::default())
            .await
            .unwrap();
        let joined = events
            .iter()
            .map(|e| e.payload.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!joined.contains("secret-val"));
        assert!(joined.contains("[REDACTED]"));

        let thinking: String = events
            .iter()
            .filter(|e| e.kind == LogKind::AgentThinking)
            .filter_map(|e| e.payload["text"].as_str())
            .collect();
        assert_eq!(thinking, "plan [REDACTED]");
        let messages: String = events
            .iter()
            .filter(|e| e.kind == LogKind::AgentMessage)
            .filter_map(|e| e.payload["text"].as_str())
            .collect();
        assert_eq!(messages, "Hello [REDACTED]");

        let started: Vec<_> = events
            .iter()
            .filter(|e| e.kind == LogKind::ToolStarted)
            .collect();
        assert_eq!(started.len(), 2);
        assert_eq!(started[0].payload["tool_call_id"], "call_1");
        assert_eq!(started[0].payload["arguments"]["path"], "a");

        let finished: Vec<_> = events
            .iter()
            .filter(|e| e.kind == LogKind::ToolFinished)
            .collect();
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].payload["tool_call_id"], "call_1");
        assert!(finished[0].payload["duration_ms"].is_u64());
        let result = &finished[0].payload["result"];
        assert_eq!(result["details"]["lines"], 1);
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.len() >= 20_000, "large result preserved");
        assert!(text.ends_with("[REDACTED]"));

        let failed: Vec<_> = events
            .iter()
            .filter(|e| e.kind == LogKind::ToolFailed)
            .collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].payload["tool_call_id"], "call_2");
        assert_eq!(failed[0].payload["error"], "edit failed");
        assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), (1..=events.len() as i64).collect::<Vec<_>>());
        assert!(events.iter().all(|e| e.attempt == Some(1)));
    }

    #[tokio::test]
    async fn disabled_thinking_skips_thinking_without_duplicating_messages() {
        let (_tmp, store, reporter) = setup("TASK-002").await;
        let mut adapter = OmpAdapter::new(reporter.clone(), logging(false), std::iter::empty());
        feed_line(&mut adapter, json!({"type":"message_start","message":{"role":"assistant","content":[],"timestamp":1}})).await.unwrap();
        feed_line(&mut adapter, json!({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"hidden"}})).await.unwrap();
        feed_line(&mut adapter, json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hidden"},{"type":"text","text":"answer"}],"stopReason":"stop","timestamp":1}})).await.unwrap();
        adapter.finish().await.unwrap();
        reporter.finish().await.unwrap();
        let events = store
            .query_task_logs("TASK-002", &LogQuery::default())
            .await
            .unwrap();
        assert!(events.iter().all(|e| e.kind != LogKind::AgentThinking));
        let messages: Vec<_> = events
            .iter()
            .filter(|e| e.kind == LogKind::AgentMessage)
            .collect();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].payload["text"], "answer");
    }
}


