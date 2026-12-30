//! Common structured task-log event model shared by executor output,
//! validation streaming and task lifecycle recording.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{FactoryError, Result};

/// Structured event categories persisted per task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LogKind {
    AttemptStarted,
    AgentThinking,
    AgentMessage,
    ToolStarted,
    ToolFinished,
    ToolFailed,
    GenericOutput,
    ValidationStarted,
    ValidationOutput,
    ValidationFinished,
    AttemptFinished,
    TaskFinished,
    ReviewStarted,
    ReviewFinished,
    ReviewSkipped,
    ReviewFailed,
    FindingCreated,
    FindingResolved,
    FindingRejected,
    ReviewExhausted,
}

/// The execution role that produced one log event. Historical rows without
/// recorded role stay `None` instead of being attributed by guesswork.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum LogRole {
    Executor,
    Advisor,
}

impl LogRole {
    pub fn as_str(self) -> &'static str {
        match self {
            LogRole::Executor => "executor",
            LogRole::Advisor => "advisor",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "executor" => Some(LogRole::Executor),
            "advisor" => Some(LogRole::Advisor),
            _ => None,
        }
    }
}

impl LogKind {
    pub const ALL: &'static [LogKind] = &[
        LogKind::AttemptStarted,
        LogKind::AgentThinking,
        LogKind::AgentMessage,
        LogKind::ToolStarted,
        LogKind::ToolFinished,
        LogKind::ToolFailed,
        LogKind::GenericOutput,
        LogKind::ValidationStarted,
        LogKind::ValidationOutput,
        LogKind::ValidationFinished,
        LogKind::AttemptFinished,
        LogKind::TaskFinished,
        LogKind::ReviewStarted,
        LogKind::ReviewFinished,
        LogKind::ReviewSkipped,
        LogKind::ReviewFailed,
        LogKind::FindingCreated,
        LogKind::FindingResolved,
        LogKind::FindingRejected,
        LogKind::ReviewExhausted,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            LogKind::AttemptStarted => "attempt_started",
            LogKind::AgentThinking => "agent_thinking",
            LogKind::AgentMessage => "agent_message",
            LogKind::ToolStarted => "tool_started",
            LogKind::ToolFinished => "tool_finished",
            LogKind::ToolFailed => "tool_failed",
            LogKind::GenericOutput => "generic_output",
            LogKind::ValidationStarted => "validation_started",
            LogKind::ValidationOutput => "validation_output",
            LogKind::ValidationFinished => "validation_finished",
            LogKind::AttemptFinished => "attempt_finished",
            LogKind::TaskFinished => "task_finished",
            LogKind::ReviewStarted => "review_started",
            LogKind::ReviewFinished => "review_finished",
            LogKind::ReviewSkipped => "review_skipped",
            LogKind::ReviewFailed => "review_failed",
            LogKind::FindingCreated => "finding_created",
            LogKind::FindingResolved => "finding_resolved",
            LogKind::FindingRejected => "finding_rejected",
            LogKind::ReviewExhausted => "review_exhausted",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|kind| kind.as_str() == value)
    }

    /// Ordinary human-readable log categories (thinking is dedicated).
    pub fn ordinary_kinds() -> Vec<LogKind> {
        Self::ALL
            .iter()
            .copied()
            .filter(|kind| !matches!(kind, LogKind::AgentThinking))
            .collect()
    }

    /// Structured review lifecycle and finding transition events.
    pub fn advisory_kinds() -> Vec<LogKind> {
        vec![
            LogKind::ReviewStarted,
            LogKind::ReviewFinished,
            LogKind::ReviewSkipped,
            LogKind::ReviewFailed,
            LogKind::FindingCreated,
            LogKind::FindingResolved,
            LogKind::FindingRejected,
            LogKind::ReviewExhausted,
        ]
    }
}

/// One persisted task-log event.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LogEvent {
    pub task_id: String,
    /// Monotonically increasing per-task sequence number (1-based).
    pub seq: i64,
    /// Execution attempt associated with the event when applicable.
    pub attempt: Option<u32>,
    /// Producing role (executor or advisor) when recorded.
    #[serde(default)]
    pub role: Option<LogRole>,
    /// Advisor run number associated with the event when applicable.
    #[serde(default)]
    pub run: Option<u32>,
    /// Advisor review round associated with the event when applicable.
    #[serde(default)]
    pub round: Option<u32>,
    /// RFC 3339 timestamp with milliseconds; `None` for migrated legacy text.
    pub timestamp: Option<String>,
    pub kind: LogKind,
    /// Output stream or logical source when applicable (`stdout`, `stderr`,
    /// `legacy`, …).
    pub stream: Option<String>,
    /// Event-specific structured payload.
    pub payload: Value,
}

/// Query/filter parameters for incremental log retrieval.
#[derive(Debug, Clone, Default)]
pub struct LogQuery {
    /// Return only events with `seq > after_seq`.
    pub after_seq: i64,
    pub attempt: Option<u32>,
    /// Restrict to events recorded with this execution role.
    pub role: Option<LogRole>,
    /// Restrict to events associated with this Advisor review round.
    pub round: Option<u32>,
    /// Restrict to these kinds. `None` means all kinds.
    pub kinds: Option<Vec<LogKind>>,
    /// Return only the last N matching events (ordered chronologically).
    pub tail: Option<usize>,
    /// Maximum number of events to return (ascending sequence order).
    pub limit: Option<usize>,
}

/// Parse a CLI/MCP category filter into event kinds.
///
/// Returns `Ok(None)` for the unfiltered set (thinking excluded unless
/// `include_thinking` is requested).
pub fn kinds_for_category(
    category: &str,
    include_thinking: bool,
) -> Result<Option<Vec<LogKind>>> {
    let category = category.trim().to_ascii_lowercase();
    let kinds = match category.as_str() {
        "" | "all" | "execution" => {
            if include_thinking {
                return Ok(None);
            }
            return Ok(Some(LogKind::ordinary_kinds()));
        }
        "tools" => vec![
            LogKind::ToolStarted,
            LogKind::ToolFinished,
            LogKind::ToolFailed,
        ],
        "validation" => vec![
            LogKind::ValidationStarted,
            LogKind::ValidationOutput,
            LogKind::ValidationFinished,
        ],
        "messages" | "message" => vec![LogKind::AgentMessage],
        "output" => vec![LogKind::GenericOutput],
        "lifecycle" => vec![
            LogKind::AttemptStarted,
            LogKind::AttemptFinished,
            LogKind::TaskFinished,
        ],
        "thinking" | "thoughts" => vec![LogKind::AgentThinking],
        "advisory" | "review" | "reviews" => LogKind::advisory_kinds(),
        other => {
            return Err(FactoryError::user(format!(
                "unknown log category '{other}'; expected tools, validation, messages, output, lifecycle, advisory, thinking, or all"
            )))
        }
    };
    Ok(Some(kinds))
}

/// Text extracted from a payload's common textual fields.
pub fn payload_text(payload: &Value) -> Option<&str> {
    for key in ["text", "content", "chunk", "message", "error", "detail"] {
        if let Some(value) = payload.get(key).and_then(Value::as_str) {
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_roundtrip() {
        for kind in LogKind::ALL {
            assert_eq!(LogKind::parse(kind.as_str()), Some(*kind));
        }
        assert_eq!(LogKind::parse("nope"), None);
    }

    #[test]
    fn categories_filter_as_expected() {
        let tools = kinds_for_category("tools", false).unwrap().unwrap();
        assert!(tools.contains(&LogKind::ToolFailed));
        assert!(!tools.contains(&LogKind::AgentMessage));
        let default = kinds_for_category("all", false).unwrap().unwrap();
        assert!(!default.contains(&LogKind::AgentThinking));
        assert!(kinds_for_category("all", true).unwrap().is_none());
        assert!(kinds_for_category("bogus", false).is_err());
    }
}
