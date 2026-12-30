use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use sqlx::QueryBuilder;
use std::path::{Path, PathBuf};

use crate::error::{FactoryError, Result};
use crate::log_event::{LogEvent, LogKind, LogQuery, LogRole};
use crate::task::{Stage, TaskState};

pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn now_iso_millis() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn now_iso_millis_plus(delay: std::time::Duration) -> String {
    let chrono_delay =
        chrono::Duration::from_std(delay).unwrap_or_else(|_| chrono::Duration::seconds(3600));
    (Utc::now() + chrono_delay).to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_ts(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| DateTime::<Utc>::from_timestamp(0, 0).unwrap())
}

/// One registered project row joined with its live configuration.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectRecord {
    pub id: String,
    pub repo_path: String,
    pub name: String,
    pub base_branch: String,
    pub registered_at: String,
}

#[derive(Debug, Clone)]
pub struct NewTask {
    pub id: String,
    pub project_id: String,
    pub title: String,
    pub specification: String,
}

/// Insertion position for a follow-up task in a linear dependency chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertPosition {
    /// Add after the current chain tail (default).
    Append,
    /// Insert immediately after the running task, or before the pending
    /// portion when no task is running.
    Next,
}

impl InsertPosition {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "append" => Ok(InsertPosition::Append),
            "next" => Ok(InsertPosition::Next),
            other => Err(FactoryError::user(format!(
                "unsupported position '{other}'; expected 'append' or 'next'"
            ))),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TaskRecord {
    pub id: String,
    pub project_id: String,
    pub title: String,
    pub specification: String,
    pub state: TaskState,
    pub submitted_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub outcome: Option<String>,
    pub failure_stage: Option<Stage>,
    pub failure_detail: Option<String>,
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub workspace_path: Option<String>,
    pub validation_json: Option<String>,
    pub executor_output_tail: Option<String>,
    /// Completed attempts in the current attempt budget.
    pub attempts_used: u32,
    /// Maximum attempts for the current attempt budget, when execution began.
    pub max_attempts: Option<u32>,
    /// Opaque persistent session handle/path, when applicable.
    pub session_id: Option<String>,
    /// Monotonic claim generation identifying the execution that currently
    /// owns this task row (stale finalization protection, R8).
    pub claim_generation: i64,
    /// Direct predecessor in the linear dependency chain, when any.
    pub depends_on: Option<String>,
    /// Direct successor IDs in the dependency chain (empty or one element).
    pub follow_ups: Vec<String>,
    /// True when this task must execute on an inherited chain branch and may
    /// never create a replacement branch from the project base branch.
    pub branch_inherited: bool,
    /// Assigned named executor alias. `None` identifies a historical record
    /// created before executor aliases existed (or a low-level direct insert)
    /// that must be resolved to an identifiable legacy executor before
    /// execution.
    pub executor_alias: Option<String>,
}

/// Outcome of an ownership-checked finalization.
///
/// `Committed` is returned only after the transaction that records the result
/// evidence and terminal state has committed. `Rejected` means the claiming
/// execution no longer owns a running/validating row; nothing was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinalizationOutcome {
    Committed,
    Rejected,
}

/// One completed attempt (implementation or repair) and its validation outcome.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TaskAttempt {
    pub id: i64,
    pub task_id: String,
    pub attempt_number: u32,
    pub started_at: String,
    pub finished_at: String,
    pub executor_success: Option<bool>,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub permission_denied: bool,
    pub output_tail: Option<String>,
    /// `PASS`, `FAIL`, `ERROR`, `SKIPPED`, or `None` when validation did not run.
    pub validation_verdict: Option<String>,
    pub validation_json: Option<String>,
    pub session_id: Option<String>,
    /// Attempt-level result: `SUCCEEDED`, `FAILED`, `EXHAUSTED`, or `ERROR`.
    pub outcome: String,
    pub error_detail: Option<String>,
}

/// Input for recording one completed attempt.
#[derive(Debug, Clone, Default)]
pub struct NewAttempt {
    pub task_id: String,
    pub attempt_number: u32,
    pub max_attempts: u32,
    pub started_at: String,
    pub finished_at: String,
    pub executor_success: Option<bool>,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub output_tail: Option<String>,
    pub validation_verdict: Option<String>,
    pub validation_json: Option<String>,
    pub session_id: Option<String>,
    pub outcome: String,
    pub error_detail: Option<String>,
}

/// Durable Advisor review run identity and effective policy snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct AdvisorRun {
    pub id: i64,
    pub run_uid: String,
    pub task_id: String,
    pub run_number: u32,
    pub status: String,
    pub reviewer_alias: Option<String>,
    pub policy_json: String,
    pub max_rounds: u32,
    pub strict: bool,
    pub exhaustion_cause: Option<String>,
    pub spec_identity: String,
    pub started_at: String,
    pub finished_at: Option<String>,
}

/// One original blocking finding with a stable per-run identifier.
#[derive(Debug, Clone, Serialize)]
pub struct AdvisorFinding {
    pub id: i64,
    pub run_id: i64,
    pub finding_key: String,
    pub origin: String,
    pub basis: Option<String>,
    pub statement: String,
    pub requirement: String,
    pub evidence: String,
    pub location: Option<String>,
    pub consequence: String,
    pub expected: String,
    pub causal_evidence: Option<String>,
    pub discovered_round: u32,
    pub discovered_attempt: u32,
    pub status: String,
    pub created_at: String,
}

/// One reasoned decision for an open finding in a verification round.
#[derive(Debug, Clone, Serialize)]
pub struct AdvisorDecision {
    pub id: i64,
    pub run_id: i64,
    pub finding_key: String,
    pub round_number: u32,
    pub decision: String,
    pub reason: String,
    pub created_at: String,
}

/// One durable Advisor invocation record (completed, error or interrupted).
#[derive(Debug, Clone, Serialize)]
pub struct AdvisorReview {
    pub id: i64,
    pub run_id: i64,
    pub round_number: u32,
    pub mode: String,
    pub attempt_number: u32,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub status: String,
    pub verdict: Option<String>,
    pub error_kind: Option<String>,
    pub error_detail: Option<String>,
    pub candidate_identity: String,
    pub spec_identity: String,
    pub validation_json: Option<String>,
    pub context_json: Option<String>,
    pub response_json: Option<String>,
    pub repair_context_json: Option<String>,
}

/// Input to start one attempt at an Advisor invocation.
#[derive(Debug, Clone)]
pub struct NewAdvisorReviewStart {
    pub run_id: i64,
    pub round_number: u32,
    pub mode: String,
    pub attempt_number: u32,
    pub started_at: String,
    pub candidate_identity: String,
    pub spec_identity: String,
    pub validation_json: Option<String>,
    pub context_json: Option<String>,
    pub repair_context_json: Option<String>,
}

/// New original finding statement to persist.
#[derive(Debug, Clone)]
pub struct NewAdvisorFinding {
    pub finding_key: String,
    pub origin: String,
    pub basis: Option<String>,
    pub statement: String,
    pub requirement: String,
    pub evidence: String,
    pub location: Option<String>,
    pub consequence: String,
    pub expected: String,
    pub causal_evidence: Option<String>,
    pub discovered_round: u32,
    pub discovered_attempt: u32,
}

/// New reasoned decision to persist for one open finding.
#[derive(Debug, Clone)]
pub struct NewAdvisorDecision {
    pub finding_key: String,
    pub round_number: u32,
    pub decision: String,
    pub reason: String,
}

/// Atomic completion payload for one valid Advisor review round.
#[derive(Debug, Clone)]
pub struct AdvisorReviewCompletion {
    pub run_id: i64,
    pub review_id: i64,
    pub verdict: String,
    pub finished_at: String,
    pub response_json: Option<String>,
    pub findings: Vec<NewAdvisorFinding>,
    pub decisions: Vec<NewAdvisorDecision>,
    pub resolved_finding_keys: Vec<String>,
    pub run_status: String,
    pub exhaustion_cause: Option<String>,
    pub run_finished_at: Option<String>,
}

/// One persisted repair invocation associated with an Advisor finding.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct AdvisorRepair {
    pub id: i64,
    pub run_id: i64,
    pub round_number: u32,
    pub finding_key: String,
    pub attempt_number: u32,
    /// Redacted repair instructions delivered for this finding.
    pub instructions: String,
    pub created_at: String,
    pub finished_at: Option<String>,
    pub attempt_outcome: Option<String>,
    pub validation_verdict: Option<String>,
    pub error_detail: Option<String>,
}

/// Finding counts by disposition for one Advisor run.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct AdvisorFindingCounts {
    pub total: u32,
    pub open: u32,
    pub resolved: u32,
}

/// Display summary of one Advisor run.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct AdvisorUnresolved {
    pub id: String,
    pub statement: String,
    pub requirement: String,
    pub location: Option<String>,
    pub reason: String,
    pub discovered_round: u32,
    pub open_rounds: u32,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct AdvisorSummary {
    pub run_uid: String,
    pub run_number: u32,
    pub status: String,
    /// Explicit outcome classification distinguishing approval, advisory
    /// warnings, strict exhaustion, review failure and skipped review.
    pub review_outcome: String,
    pub reviewer: Option<String>,
    pub used_rounds: u32,
    pub allowed_rounds: u32,
    pub max_rounds: u32,
    pub strict: bool,
    pub duration_seconds: Option<i64>,
    pub exhaustion_cause: Option<String>,
    pub error_detail: Option<String>,
    pub finding_counts: AdvisorFindingCounts,
    pub candidate_identity: Option<String>,
    pub unresolved: Vec<AdvisorUnresolved>,
    pub started_at: String,
    pub finished_at: Option<String>,
}

/// Classify an Advisor run status without consulting current configuration.
pub fn advisor_review_outcome(status: &str, strict: bool) -> &'static str {
    match status {
        "SKIPPED" => "skipped",
        "APPROVED" => "approved",
        "EXHAUSTED" if strict => "strict_exhaustion",
        "EXHAUSTED" => "advisory_warnings",
        "ERROR" => "execution_failure",
        "INTERRUPTED" => "interrupted",
        "IN_PROGRESS" => "in_progress",
        _ => "unknown",
    }
}

/// Whole-second duration between two persisted RFC 3339 timestamps.
pub fn elapsed_seconds(started_at: &str, finished_at: Option<&str>) -> Option<i64> {
    let finished = finished_at?;
    let seconds = parse_ts(finished)
        .signed_duration_since(parse_ts(started_at))
        .num_seconds();
    Some(seconds.max(0))
}

/// Build the display summary for one persisted Advisor run. Used both by the
/// inspection surfaces and by notification rendering inside transactions.
fn build_advisor_summary(
    run: AdvisorRun,
    reviews: &[AdvisorReview],
    findings: &[AdvisorFinding],
    decisions: &[AdvisorDecision],
) -> AdvisorSummary {
    let used_rounds = reviews
        .iter()
        .filter(|review| review.status == "completed")
        .count() as u32;
    let error_detail = reviews
        .iter()
        .rev()
        .find(|review| review.status == "error")
        .and_then(|review| review.error_detail.clone());
    let candidate_identity = reviews
        .iter()
        .rev()
        .find(|review| review.status == "completed")
        .map(|review| review.candidate_identity.clone());
    let total = findings.len() as u32;
    let open_count = findings.iter().filter(|f| f.status == "open").count() as u32;
    let resolved_count = findings
        .iter()
        .filter(|f| f.status == "resolved")
        .count() as u32;
    let mut unresolved = Vec::new();
    for finding in findings.iter().filter(|f| f.status == "open") {
        let reason = decisions
            .iter()
            .rev()
            .find(|decision| decision.finding_key == finding.finding_key)
            .map(|decision| decision.reason.clone())
            .unwrap_or_else(|| {
                format!(
                    "unresolved {} blocker from round {} (no later evaluation recorded)",
                    finding.origin, finding.discovered_round
                )
            });
        let open_rounds = if used_rounds >= finding.discovered_round {
            used_rounds - finding.discovered_round + 1
        } else {
            1
        };
        unresolved.push(AdvisorUnresolved {
            id: finding.finding_key.clone(),
            statement: finding.statement.clone(),
            requirement: finding.requirement.clone(),
            location: finding.location.clone(),
            reason,
            discovered_round: finding.discovered_round,
            open_rounds,
        });
    }
    let review_outcome = advisor_review_outcome(&run.status, run.strict).to_string();
    AdvisorSummary {
        run_uid: run.run_uid,
        run_number: run.run_number,
        status: run.status,
        review_outcome,
        reviewer: run.reviewer_alias,
        used_rounds,
        allowed_rounds: run.max_rounds,
        max_rounds: run.max_rounds,
        strict: run.strict,
        duration_seconds: elapsed_seconds(&run.started_at, run.finished_at.as_deref()),
        exhaustion_cause: run.exhaustion_cause,
        error_detail,
        finding_counts: AdvisorFindingCounts {
            total,
            open: open_count,
            resolved: resolved_count,
        },
        candidate_identity,
        unresolved,
        started_at: run.started_at,
        finished_at: run.finished_at,
    }
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct TaskEvent {
    pub task_id: String,
    pub at: String,
    pub kind: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NotificationRecord {
    pub id: i64,
    pub task_id: String,
    pub project_id: Option<String>,
    pub event: String,
    pub message: String,
    pub status: String,
    pub attempts: i64,
    pub next_attempt_at: Option<String>,
    pub last_error: Option<String>,
    pub created_at: String,
    pub delivered_at: Option<String>,
    /// Originating Advisor run/round binding when applicable. Content is
    /// rendered at enqueue time and never rewritten by later task changes.
    pub run_id: Option<i64>,
    pub run_number: Option<u32>,
    pub round_number: Option<u32>,
}

#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
    machine_config_path: Option<PathBuf>,
    /// Optional credential store for legacy log redaction; defaults to the
    /// native OS store when absent.
    credentials: Option<std::sync::Arc<dyn crate::secrets::CredentialStore>>,
    /// Test/alternate process-environment lookup for env-mode redaction.
    env_provider: Option<
        std::sync::Arc<dyn Fn(&str) -> Option<String> + Send + Sync>,
    >,
    /// Test seam: when positive, the next N `claim_next_task` calls fail
    /// with a transient storage error before touching the database (R9).
    fail_claims: std::sync::Arc<std::sync::atomic::AtomicI64>,
    /// Test seam: when positive, the next N `claim_next_task` calls sleep
    /// first, so shutdown can arrive while a claim is in flight (R6).
    slow_claims: std::sync::Arc<std::sync::atomic::AtomicI64>,
}

const MIGRATION_V1: &str = r#"
CREATE TABLE IF NOT EXISTS schema_version (
    version INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS projects (
    id            TEXT PRIMARY KEY,
    repo_path     TEXT NOT NULL UNIQUE,
    name          TEXT NOT NULL,
    base_branch   TEXT NOT NULL DEFAULT 'main',
    registered_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS tasks (
    id                  TEXT PRIMARY KEY,
    project_id          TEXT NOT NULL REFERENCES projects(id),
    title               TEXT NOT NULL,
    specification       TEXT NOT NULL,
    state               TEXT NOT NULL,
    submitted_at        TEXT NOT NULL,
    started_at          TEXT,
    finished_at         TEXT,
    outcome             TEXT,
    failure_stage       TEXT,
    failure_detail      TEXT,
    branch              TEXT,
    commit_ref          TEXT,
    workspace_path      TEXT,
    validation_json     TEXT,
    executor_output_tail TEXT
);
CREATE TABLE IF NOT EXISTS task_events (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id TEXT NOT NULL REFERENCES tasks(id),
    at      TEXT NOT NULL,
    kind    TEXT NOT NULL,
    detail  TEXT
);
CREATE INDEX IF NOT EXISTS idx_tasks_state ON tasks(state);
CREATE INDEX IF NOT EXISTS idx_tasks_project ON tasks(project_id);
"#;

const MIGRATION_V2: &str = r#"
CREATE TABLE IF NOT EXISTS notifications (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id         TEXT NOT NULL REFERENCES tasks(id),
    project_id      TEXT,
    event           TEXT NOT NULL,
    message         TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'pending',
    attempts        INTEGER NOT NULL DEFAULT 0,
    next_attempt_at TEXT,
    last_attempt_at TEXT,
    last_error      TEXT,
    created_at      TEXT NOT NULL,
    delivered_at    TEXT
);
CREATE INDEX IF NOT EXISTS idx_notifications_due
    ON notifications(status, next_attempt_at);
"#;

const MIGRATION_V3: &str = r#"
ALTER TABLE tasks ADD COLUMN attempts_used INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tasks ADD COLUMN max_attempts INTEGER;
ALTER TABLE tasks ADD COLUMN session_id TEXT;
CREATE TABLE IF NOT EXISTS task_attempts (
    id                    INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id               TEXT NOT NULL REFERENCES tasks(id),
    attempt_number        INTEGER NOT NULL,
    started_at            TEXT NOT NULL,
    finished_at           TEXT NOT NULL,
    executor_success      INTEGER,
    exit_code             INTEGER,
    timed_out             INTEGER NOT NULL DEFAULT 0,
    permission_denied     INTEGER NOT NULL DEFAULT 0,
    output_tail           TEXT,
    validation_verdict    TEXT,
    validation_json       TEXT,
    session_id            TEXT,
    outcome               TEXT NOT NULL,
    error_detail          TEXT
);
CREATE INDEX IF NOT EXISTS idx_task_attempts_task ON task_attempts(task_id);
"#;

const MIGRATION_V4: &str = r#"
CREATE TABLE IF NOT EXISTS task_log_events (
    task_id   TEXT NOT NULL REFERENCES tasks(id),
    seq       INTEGER NOT NULL,
    attempt   INTEGER,
    timestamp TEXT,
    kind      TEXT NOT NULL,
    stream    TEXT,
    payload   TEXT NOT NULL,
    PRIMARY KEY (task_id, seq)
);
CREATE INDEX IF NOT EXISTS idx_task_log_events_kind
    ON task_log_events(task_id, kind);
CREATE TABLE IF NOT EXISTS legacy_log_migrations (
    task_id     TEXT PRIMARY KEY,
    migrated_at TEXT NOT NULL,
    bytes       INTEGER NOT NULL,
    event_seq   INTEGER NOT NULL
);
"#;

const MIGRATION_V5: &str = r#"
ALTER TABLE tasks ADD COLUMN claim_generation INTEGER NOT NULL DEFAULT 0;
"#;

const MIGRATION_V6: &str = r#"
ALTER TABLE tasks ADD COLUMN depends_on TEXT;
ALTER TABLE tasks ADD COLUMN branch_inherited INTEGER NOT NULL DEFAULT 0;
CREATE UNIQUE INDEX IF NOT EXISTS idx_tasks_depends_on
    ON tasks(depends_on) WHERE depends_on IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_tasks_branch
    ON tasks(project_id, branch);
"#;

const MIGRATION_V7: &str = r#"
ALTER TABLE tasks ADD COLUMN executor_alias TEXT;
"#;

const MIGRATION_V8: &str = r#"
CREATE TABLE IF NOT EXISTS advisor_runs (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    run_uid           TEXT NOT NULL UNIQUE,
    task_id           TEXT NOT NULL REFERENCES tasks(id),
    run_number        INTEGER NOT NULL,
    status            TEXT NOT NULL,
    reviewer_alias    TEXT,
    policy_json       TEXT NOT NULL,
    max_rounds        INTEGER NOT NULL DEFAULT 0,
    strict            INTEGER NOT NULL DEFAULT 0,
    exhaustion_cause  TEXT,
    spec_identity     TEXT NOT NULL DEFAULT '',
    started_at        TEXT NOT NULL,
    finished_at       TEXT,
    UNIQUE(task_id, run_number)
);
CREATE INDEX IF NOT EXISTS idx_advisor_runs_task ON advisor_runs(task_id);
CREATE TABLE IF NOT EXISTS advisor_reviews (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id              INTEGER NOT NULL REFERENCES advisor_runs(id),
    round_number        INTEGER NOT NULL,
    mode                TEXT NOT NULL,
    attempt_number      INTEGER NOT NULL,
    started_at          TEXT NOT NULL,
    finished_at         TEXT,
    status              TEXT NOT NULL,
    verdict             TEXT,
    error_kind          TEXT,
    error_detail        TEXT,
    candidate_identity  TEXT NOT NULL DEFAULT '',
    spec_identity       TEXT NOT NULL DEFAULT '',
    validation_json     TEXT,
    context_json        TEXT,
    response_json       TEXT,
    repair_context_json TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_advisor_reviews_completed
    ON advisor_reviews(run_id, round_number) WHERE status = 'completed';
CREATE INDEX IF NOT EXISTS idx_advisor_reviews_run ON advisor_reviews(run_id);
CREATE TABLE IF NOT EXISTS advisor_findings (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id            INTEGER NOT NULL REFERENCES advisor_runs(id),
    finding_key       TEXT NOT NULL,
    origin            TEXT NOT NULL,
    basis             TEXT,
    statement         TEXT NOT NULL,
    requirement       TEXT NOT NULL,
    evidence          TEXT NOT NULL,
    location          TEXT,
    consequence       TEXT NOT NULL,
    expected          TEXT NOT NULL,
    causal_evidence   TEXT,
    discovered_round  INTEGER NOT NULL,
    discovered_attempt INTEGER NOT NULL,
    status            TEXT NOT NULL DEFAULT 'open',
    created_at        TEXT NOT NULL,
    UNIQUE(run_id, finding_key)
);
CREATE INDEX IF NOT EXISTS idx_advisor_findings_run ON advisor_findings(run_id);
CREATE TABLE IF NOT EXISTS advisor_decisions (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id        INTEGER NOT NULL REFERENCES advisor_runs(id),
    finding_key   TEXT NOT NULL,
    round_number  INTEGER NOT NULL,
    decision      TEXT NOT NULL,
    reason        TEXT NOT NULL,
    created_at    TEXT NOT NULL,
    UNIQUE(run_id, finding_key, round_number)
);
CREATE INDEX IF NOT EXISTS idx_advisor_decisions_run ON advisor_decisions(run_id);
"#;

const MIGRATION_V9: &str = r#"
ALTER TABLE task_log_events ADD COLUMN role TEXT;
ALTER TABLE task_log_events ADD COLUMN run_number INTEGER;
ALTER TABLE task_log_events ADD COLUMN round_number INTEGER;
CREATE INDEX IF NOT EXISTS idx_task_log_events_role
    ON task_log_events(task_id, role);
CREATE TABLE IF NOT EXISTS advisor_repairs (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id            INTEGER NOT NULL REFERENCES advisor_runs(id),
    round_number      INTEGER NOT NULL,
    finding_key       TEXT NOT NULL,
    attempt_number    INTEGER NOT NULL,
    instructions      TEXT NOT NULL,
    created_at        TEXT NOT NULL,
    finished_at       TEXT,
    attempt_outcome   TEXT,
    validation_verdict TEXT,
    error_detail      TEXT,
    UNIQUE(run_id, round_number, finding_key, attempt_number)
);
CREATE INDEX IF NOT EXISTS idx_advisor_repairs_run ON advisor_repairs(run_id);
"#;

const MIGRATION_V10: &str = r#"
ALTER TABLE notifications ADD COLUMN run_id INTEGER;
ALTER TABLE notifications ADD COLUMN run_number INTEGER;
ALTER TABLE notifications ADD COLUMN round_number INTEGER;
ALTER TABLE notifications ADD COLUMN dedupe_key TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS idx_notifications_dedupe
    ON notifications(dedupe_key) WHERE dedupe_key IS NOT NULL;
"#;

const SCHEMA_VERSION: i64 = 10;

/// Every column needed to construct a [`TaskRecord`].
const TASK_COLUMNS: &str = "id, project_id, title, specification, state, submitted_at, started_at, \
finished_at, outcome, failure_stage, failure_detail, branch, commit_ref, workspace_path, \
validation_json, executor_output_tail, attempts_used, max_attempts, session_id, \
claim_generation, depends_on, branch_inherited, executor_alias";

/// Complete the result-state -> Terminal transition inside an open
/// transaction, inserting the terminal event at most once for the current
/// result (R5). Event order scopes idempotency per execution: a terminal
/// event recorded after the latest result event belongs to this result,
/// while a terminal event from an earlier generation precedes the newer
/// result event and never suppresses its terminal transition.
async fn terminalize_result(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: &str,
    at: &str,
) -> Result<()> {
    let updated = sqlx::query(
        "UPDATE tasks SET state = 'terminal'
         WHERE id = ? AND state IN ('completed', 'failed', 'withdrawn')",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?;
    if updated.rows_affected() == 0 {
        return Ok(());
    }
    let latest_result: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(id) FROM task_events
         WHERE task_id = ?
           AND kind IN ('result_completed', 'result_failed', 'result_withdrawn')",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await?;
    let already_terminalized: i64 = match latest_result {
        Some(result_event_id) => sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1 FROM task_events
                WHERE task_id = ? AND kind = 'state_terminal' AND id > ?
            )",
        )
        .bind(id)
        .bind(result_event_id)
        .fetch_one(&mut **tx)
        .await?,
        None => 0,
    };
    if already_terminalized == 0 {
        sqlx::query(
            "INSERT INTO task_events (task_id, at, kind, detail)
             VALUES (?, ?, 'state_terminal', NULL)",
        )
        .bind(id)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// True when a predecessor's dependency is satisfied: it completed
/// successfully or was explicitly skipped through recovery.
fn is_satisfied(t: &TaskRecord) -> bool {
    matches!(display_state(t).as_str(), "completed" | "skipped")
}

/// True when the task ended in failure and is eligible for retry/insert-fix/
/// skip recovery actions.
fn is_failed_task(t: &TaskRecord) -> bool {
    t.state == TaskState::Failed
        || (t.state == TaskState::Terminal
            && matches!(
                t.outcome.as_deref(),
                Some("failed")
                    | Some("interrupted")
                    | Some("EXHAUSTED")
                    | Some("ERROR")
                    | Some("exhausted")
                    | Some("error")
            ))
}

async fn load_task_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: &str,
) -> Result<Option<TaskRecord>> {
    let sql = format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = ?");
    let row = sqlx::query_as::<_, TaskRow>(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.map(TaskRow::into_record))
}

/// Load the full linear chain containing `task_id` in root-to-tail order and
/// the index of `task_id` inside it. Rejects cycles and missing links.
async fn load_chain_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    task_id: &str,
) -> Result<(Vec<TaskRecord>, usize)> {
    let target = load_task_tx(tx, task_id)
        .await?
        .ok_or_else(|| FactoryError::UnknownTask(task_id.to_string()))?;
    let mut before: Vec<TaskRecord> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    seen.insert(target.id.clone());
    let mut cursor = target.depends_on.clone();
    while let Some(pred_id) = cursor {
        if !seen.insert(pred_id.clone()) {
            return Err(FactoryError::user(format!(
                "cyclic dependency chain detected at task '{pred_id}'"
            )));
        }
        let pred = load_task_tx(tx, &pred_id).await?.ok_or_else(|| {
            FactoryError::user(format!(
                "dependency chain is inconsistent: task '{}' references missing predecessor '{pred_id}'",
                task_id
            ))
        })?;
        cursor = pred.depends_on.clone();
        before.push(pred);
    }
    before.reverse();
    let index = before.len();
    let mut chain = before;
    chain.push(target);
    let mut current_id = chain[index].id.clone();
    loop {
        let sql = format!("SELECT {TASK_COLUMNS} FROM tasks WHERE depends_on = ?");
        let next = sqlx::query_as::<_, TaskRow>(sqlx::AssertSqlSafe(sql))
            .bind(&current_id)
            .fetch_optional(&mut **tx)
            .await?;
        let Some(next) = next else { break };
        let next = next.into_record();
        if !seen.insert(next.id.clone()) {
            return Err(FactoryError::user(format!(
                "cyclic dependency chain detected at task '{}'",
                next.id
            )));
        }
        current_id = next.id.clone();
        chain.push(next);
    }
    Ok((chain, index))
}

/// Resolve the shared branch of a chain. All persisted branch values must
/// agree; otherwise the chain is inconsistent and must not execute.
fn resolve_chain_branch(chain: &[TaskRecord]) -> Result<String> {
    let root = &chain[0];
    let mut resolved: Option<String> = None;
    for task in chain {
        if let Some(branch) = task.branch.as_deref() {
            match &resolved {
                Some(existing) if existing != branch => {
                    return Err(FactoryError::user(format!(
                        "inconsistent branch metadata in dependency chain: '{}' vs '{}'",
                        existing, branch
                    )));
                }
                None => resolved = Some(branch.to_string()),
                _ => {}
            }
        }
    }
    Ok(resolved.unwrap_or_else(|| crate::task::task_branch_name(&root.id, &root.title)))
}

async fn allocate_task_id_tx(tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>) -> Result<String> {
    let max: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(CAST(substr(id, 6) AS INTEGER)), 0) FROM tasks WHERE id LIKE 'TASK-%'",
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok(format!("TASK-{:03}", max + 1))
}

/// Promote the direct successor of `predecessor_id` from blocked to queued
/// and record the release event. Returns the promoted task id, if any.
async fn release_successor_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    predecessor_id: &str,
    at: &str,
    detail: &str,
) -> Result<Option<String>> {
    let successor: Option<String> =
        sqlx::query_scalar("SELECT id FROM tasks WHERE depends_on = ?")
            .bind(predecessor_id)
            .fetch_optional(&mut **tx)
            .await?;
    let Some(successor) = successor else {
        return Ok(None);
    };
    let promoted = sqlx::query("UPDATE tasks SET state = 'queued' WHERE id = ? AND state = 'blocked'")
        .bind(&successor)
        .execute(&mut **tx)
        .await?;
    if promoted.rows_affected() == 0 {
        return Ok(None);
    }
    sqlx::query("INSERT INTO task_events (task_id, at, kind, detail) VALUES (?, ?, 'dependency_released', ?)")
        .bind(&successor)
        .bind(at)
        .bind(detail)
        .execute(&mut **tx)
        .await?;
    Ok(Some(successor))
}

impl Store {
    pub fn pool(&self) -> &sqlx::SqlitePool {
        &self.pool
    }

    pub async fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .busy_timeout(std::time::Duration::from_secs(10));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(opts)
            .await?;
        let store = Store {
            pool,
            machine_config_path: None,
            credentials: None,
            env_provider: None,
            fail_claims: std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0)),
            slow_claims: std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0)),
        };
        store.migrate().await?;
        Ok(store)
    }

    /// Open an existing database without creating or migrating it. Used by
    /// inspection-only commands such as configuration migration previews so
    /// they never mutate storage.
    pub async fn open_read_only(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Err(FactoryError::user(format!(
                "factory storage database {} does not exist; run `factory init` in your repository first",
                path.display()
            )));
        }
        let options = || {
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(false)
                .read_only(true)
                .busy_timeout(std::time::Duration::from_secs(10))
        };
        let mut wal_name = path.as_os_str().to_os_string();
        wal_name.push("-wal");
        let has_wal = PathBuf::from(wal_name).exists();
        let pool = if has_wal {
            // A live/uncheckpointed WAL requires shared-memory access.
            match SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(options())
                .await
            {
                Ok(pool) => pool,
                Err(_) => {
                    SqlitePoolOptions::new()
                        .max_connections(1)
                        .connect_with(options().immutable(true))
                        .await?
                }
            }
        } else {
            // No WAL: open immutably so SQLite never creates -wal/-shm files
            // during an inspection-only command.
            SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(options().immutable(true))
                .await?
        };
        Ok(Store {
            pool,
            machine_config_path: None,
            credentials: None,
            env_provider: None,
            fail_claims: std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0)),
            slow_claims: std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0)),
        })
    }

    /// Test/alternate machine configuration path; defaults to FACTORY_HOME.
    pub fn with_machine_config_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.machine_config_path = Some(path.into());
        self
    }

    /// Test/alternate credential store for legacy log redaction.
    pub fn with_credentials(
        mut self,
        credentials: std::sync::Arc<dyn crate::secrets::CredentialStore>,
    ) -> Self {
        self.credentials = Some(credentials);
        self
    }

    /// Test/alternate process-environment lookup for env-mode redaction.
    pub fn with_env_provider(
        mut self,
        provider: std::sync::Arc<dyn Fn(&str) -> Option<String> + Send + Sync>,
    ) -> Self {
        self.env_provider = Some(provider);
        self
    }

    async fn migrate(&self) -> Result<()> {
        sqlx::query("PRAGMA journal_mode=WAL").execute(&self.pool).await.ok();
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS schema_version (
                version INTEGER NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;
        // MAX over an empty table yields a NULL row, not "no rows";
        // COALESCE keeps fresh databases on the migration path.
        let current: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM schema_version")
                .fetch_one(&self.pool)
                .await?;
        if current > SCHEMA_VERSION {
            return Err(FactoryError::user(format!(
                "database schema version {current} is newer than this application supports ({SCHEMA_VERSION}); update the factory executable"
            )));
        }
        let mut version = current;
        if version < 1 {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            // sqlx prepares one statement at a time; run each DDL
            // statement of the migration separately.
            for stmt in MIGRATION_V1.split(';') {
                if !stmt.trim().is_empty() {
                    sqlx::query(stmt).execute(&mut *tx).await?;
                }
            }
            sqlx::query("INSERT INTO schema_version (version) VALUES (?)")
                .bind(1_i64)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            tracing::info!("initialized schema version 1");
            version = 1;
        }
        if version < 2 {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            for stmt in MIGRATION_V2.split(';') {
                if !stmt.trim().is_empty() {
                    sqlx::query(stmt).execute(&mut *tx).await?;
                }
            }
            sqlx::query("INSERT INTO schema_version (version) VALUES (?)")
                .bind(2_i64)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            tracing::info!("migrated schema {version} -> 2");
            version = 2;
        }
        if version < 3 {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            for stmt in MIGRATION_V3.split(';') {
                if !stmt.trim().is_empty() {
                    sqlx::query(stmt).execute(&mut *tx).await?;
                }
            }
            sqlx::query("INSERT INTO schema_version (version) VALUES (?)")
                .bind(3_i64)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            tracing::info!("migrated schema {version} -> 3");
            version = 3;
        }
        if version < 4 {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            for stmt in MIGRATION_V4.split(';') {
                if !stmt.trim().is_empty() {
                    sqlx::query(stmt).execute(&mut *tx).await?;
                }
            }
            sqlx::query("INSERT INTO schema_version (version) VALUES (?)")
                .bind(4_i64)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            tracing::info!("migrated schema {version} -> 4");
            version = 4;
        }
        if version < 5 {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            for stmt in MIGRATION_V5.split(';') {
                if !stmt.trim().is_empty() {
                    sqlx::query(stmt).execute(&mut *tx).await?;
                }
            }
            sqlx::query("INSERT INTO schema_version (version) VALUES (?)")
                .bind(5_i64)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            tracing::info!("migrated schema {version} -> 5");
            version = 5;
        }
        if version < 6 {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            for stmt in MIGRATION_V6.split(';') {
                if !stmt.trim().is_empty() {
                    sqlx::query(stmt).execute(&mut *tx).await?;
                }
            }
            sqlx::query("INSERT INTO schema_version (version) VALUES (?)")
                .bind(6_i64)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            tracing::info!("migrated schema {version} -> 6");
            version = 6;
        }
        if version < 7 {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            for stmt in MIGRATION_V7.split(';') {
                if !stmt.trim().is_empty() {
                    sqlx::query(stmt).execute(&mut *tx).await?;
                }
            }
            sqlx::query("INSERT INTO schema_version (version) VALUES (?)")
                .bind(7_i64)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            tracing::info!("migrated schema {version} -> 7");
            version = 7;
        }
        if version < 8 {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            for stmt in MIGRATION_V8.split(';') {
                if !stmt.trim().is_empty() {
                    sqlx::query(stmt).execute(&mut *tx).await?;
                }
            }
            sqlx::query("INSERT INTO schema_version (version) VALUES (?)")
                .bind(8_i64)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            tracing::info!("migrated schema {version} -> 8");
            version = 8;
        }
        if version < 9 {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            for stmt in MIGRATION_V9.split(';') {
                if !stmt.trim().is_empty() {
                    sqlx::query(stmt).execute(&mut *tx).await?;
                }
            }
            sqlx::query("INSERT INTO schema_version (version) VALUES (?)")
                .bind(9_i64)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            tracing::info!("migrated schema {version} -> 9");
            version = 9;
        }
        if version < 10 {
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            for stmt in MIGRATION_V10.split(';') {
                if !stmt.trim().is_empty() {
                    sqlx::query(stmt).execute(&mut *tx).await?;
                }
            }
            sqlx::query("INSERT INTO schema_version (version) VALUES (?)")
                .bind(10_i64)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            tracing::info!("migrated schema {version} -> 10");
            version = 10;
        }
        let _ = version;
        Ok(())
    }

    /// Runtime machine configuration using the store's test/alternate path
    /// when configured, otherwise the standard `FACTORY_HOME` path.
    pub fn load_machine_config(&self) -> Result<crate::secrets::MachineConfig> {
        crate::secrets::MachineConfig::load_runtime_at(self.machine_config_path.as_deref())
    }

    pub fn machine_config_path(&self) -> Option<&Path> {
        self.machine_config_path.as_deref()
    }

    // ----- projects -----

    pub async fn register_project(
        &self,
        id: &str,
        repo_path: &str,
        name: &str,
        base_branch: &str,
    ) -> Result<ProjectRecord> {
        let at = now_iso();
        sqlx::query(
            "INSERT INTO projects (id, repo_path, name, base_branch, registered_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET
                repo_path = excluded.repo_path,
                name = excluded.name,
                base_branch = excluded.base_branch",
        )
        .bind(id)
        .bind(repo_path)
        .bind(name)
        .bind(base_branch)
        .bind(&at)
        .execute(&self.pool)
        .await?;
        Ok(ProjectRecord {
            id: id.to_string(),
            repo_path: repo_path.to_string(),
            name: name.to_string(),
            base_branch: base_branch.to_string(),
            registered_at: at,
        })
    }

    pub async fn list_projects(&self) -> Result<Vec<ProjectRecord>> {
        let rows: Vec<(String, String, String, String, String)> = sqlx::query_as(
            "SELECT id, repo_path, name, base_branch, registered_at FROM projects ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, repo_path, name, base_branch, registered_at)| ProjectRecord {
                id,
                repo_path,
                name,
                base_branch,
                registered_at,
            })
            .collect())
    }

    pub async fn get_project(&self, id: &str) -> Result<Option<ProjectRecord>> {
        let row: Option<(String, String, String, String, String)> = sqlx::query_as(
            "SELECT id, repo_path, name, base_branch, registered_at FROM projects WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(id, repo_path, name, base_branch, registered_at)| ProjectRecord {
            id,
            repo_path,
            name,
            base_branch,
            registered_at,
        }))
    }

    pub async fn project_by_path(&self, repo_path: &str) -> Result<Option<ProjectRecord>> {
        let row: Option<(String, String, String, String, String)> = sqlx::query_as(
            "SELECT id, repo_path, name, base_branch, registered_at FROM projects WHERE repo_path = ?",
        )
        .bind(repo_path)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(id, repo_path, name, base_branch, registered_at)| ProjectRecord {
            id,
            repo_path,
            name,
            base_branch,
            registered_at,
        }))
    }

    // ----- tasks -----

    /// Persist a submitted task and its initial event atomically (R15).
    pub async fn insert_task(&self, t: &NewTask) -> Result<TaskRecord> {
        let at = now_iso();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "INSERT INTO tasks (id, project_id, title, specification, state, submitted_at)
             VALUES (?, ?, ?, ?, 'queued', ?)",
        )
        .bind(&t.id)
        .bind(&t.project_id)
        .bind(&t.title)
        .bind(&t.specification)
        .bind(&at)
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO task_events (task_id, at, kind, detail) VALUES (?, ?, 'submitted', NULL)")
            .bind(&t.id)
            .bind(&at)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(TaskRecord {
            id: t.id.clone(),
            project_id: t.project_id.clone(),
            title: t.title.clone(),
            specification: t.specification.clone(),
            state: TaskState::Queued,
            submitted_at: at,
            started_at: None,
            finished_at: None,
            outcome: None,
            failure_stage: None,
            failure_detail: None,
            branch: None,
            commit: None,
            workspace_path: None,
            validation_json: None,
            executor_output_tail: None,
            attempts_used: 0,
            max_attempts: None,
            session_id: None,
            claim_generation: 0,
            depends_on: None,
            follow_ups: Vec::new(),
            branch_inherited: false,
            executor_alias: None,
        })
    }

    /// Generate the next sequential task id (TASK-001, TASK-002, ...).
    pub async fn next_task_id(&self) -> Result<String> {
        let max: Option<i64> = sqlx::query_scalar(
            "SELECT MAX(CAST(substr(id, 6) AS INTEGER)) FROM tasks WHERE id LIKE 'TASK-%'",
        )
        .fetch_optional(&self.pool)
        .await?;
        let n = max.unwrap_or(0) + 1;
        Ok(format!("TASK-{n:03}"))
    }

    pub async fn get_task(&self, id: &str) -> Result<Option<TaskRecord>> {
        let sql = format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = ?");
        let row = sqlx::query_as::<_, TaskRow>(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let mut record = row.into_record();
        record.follow_ups = self.follow_ups_of(id).await?;
        Ok(Some(record))
    }

    /// Direct successor IDs of a task in its linear dependency chain.
    pub async fn follow_ups_of(&self, id: &str) -> Result<Vec<String>> {
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT id FROM tasks WHERE depends_on = ? ORDER BY submitted_at, id")
                .bind(id)
                .fetch_all(&self.pool)
                .await?;
        Ok(rows)
    }

    /// Withdraw a queued task; rejects any other current state (R18).
    pub async fn withdraw_task(&self, id: &str) -> Result<TaskRecord> {
        let task = self
            .get_task(id)
            .await?
            .ok_or_else(|| FactoryError::UnknownTask(id.to_string()))?;
        if !matches!(task.state, TaskState::Queued | TaskState::Blocked) {
            return Err(FactoryError::WithdrawRejected {
                task: id.to_string(),
                state: task.state.as_str().to_string(),
            });
        }
        self.finish(id, TaskState::Withdrawn, Some("withdrawn by owner"), None, None)
            .await?;
        self.get_task(id)
            .await?
            .ok_or_else(|| FactoryError::UnknownTask(id.to_string()))
    }

    pub async fn list_tasks(&self, project_id: Option<&str>) -> Result<Vec<TaskRecord>> {
        let rows = if let Some(pid) = project_id {
            let sql = format!(
                "SELECT {TASK_COLUMNS} FROM tasks WHERE project_id = ? ORDER BY submitted_at, id"
            );
            sqlx::query_as::<_, TaskRow>(sqlx::AssertSqlSafe(sql))
                .bind(pid)
                .fetch_all(&self.pool)
                .await?
        } else {
            let sql = format!("SELECT {TASK_COLUMNS} FROM tasks ORDER BY submitted_at, id");
            sqlx::query_as::<_, TaskRow>(sqlx::AssertSqlSafe(sql))
                .fetch_all(&self.pool)
                .await?
        };
        let links: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT id, depends_on FROM tasks")
                .fetch_all(&self.pool)
                .await?;
        let mut successors: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for (id, depends_on) in links {
            if let Some(pred) = depends_on {
                successors.entry(pred).or_default().push(id);
            }
        }
        Ok(rows
            .into_iter()
            .map(TaskRow::into_record)
            .map(|mut t| {
                t.follow_ups = successors.remove(&t.id).unwrap_or_default();
                t
            })
            .collect())
    }

    /// Atomically allocate an id, persist a standalone task and its
    /// initial event.
    pub async fn insert_standalone(
        &self,
        project_id: &str,
        title: &str,
        specification: &str,
    ) -> Result<TaskRecord> {
        self.insert_standalone_with_executor(project_id, title, specification, None)
            .await
    }

    /// Atomically allocate an id, persist a standalone task, its assigned
    /// executor alias and its initial event.
    pub async fn insert_standalone_with_executor(
        &self,
        project_id: &str,
        title: &str,
        specification: &str,
        executor_alias: Option<&str>,
    ) -> Result<TaskRecord> {
        let at = now_iso();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let id = allocate_task_id_tx(&mut tx).await?;
        sqlx::query(
            "INSERT INTO tasks
                (id, project_id, title, specification, state, submitted_at, executor_alias)
             VALUES (?, ?, ?, ?, 'queued', ?, ?)",
        )
        .bind(&id)
        .bind(project_id)
        .bind(title)
        .bind(specification)
        .bind(&at)
        .bind(executor_alias)
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO task_events (task_id, at, kind, detail) VALUES (?, ?, 'submitted', NULL)")
            .bind(&id)
            .bind(&at)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.get_task(&id)
            .await?
            .ok_or_else(|| FactoryError::user(format!("inserted task '{id}' disappeared")))
    }

    /// Atomically submit a follow-up task into the linear chain of
    /// `follow_up_to`, preserving chain consistency under concurrent
    /// submissions (BEGIN IMMEDIATE serializes chain mutations).
    pub async fn submit_follow_up(
        &self,
        project_id: &str,
        title: &str,
        specification: &str,
        follow_up_to: &str,
        position: InsertPosition,
    ) -> Result<TaskRecord> {
        self.submit_follow_up_with_executor(
            project_id,
            title,
            specification,
            follow_up_to,
            position,
            None,
        )
        .await
    }

    /// Atomically submit a follow-up task into the linear chain of
    /// `follow_up_to`, persisting its assigned executor alias with the
    /// blocking/queued state.
    pub async fn submit_follow_up_with_executor(
        &self,
        project_id: &str,
        title: &str,
        specification: &str,
        follow_up_to: &str,
        position: InsertPosition,
        executor_alias: Option<&str>,
    ) -> Result<TaskRecord> {
        let at = now_iso();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let (chain, referenced) = load_chain_tx(&mut tx, follow_up_to).await?;
        if chain[referenced].project_id != project_id {
            return Err(FactoryError::user(format!(
                "task '{follow_up_to}' belongs to project '{}', not '{project_id}'",
                chain[referenced].project_id
            )));
        }
        let branch = resolve_chain_branch(&chain)?;
        let (anchor, successor) = match position {
            InsertPosition::Append => (chain.last().cloned(), None),
            InsertPosition::Next => {
                if let Some(running) = chain
                    .iter()
                    .position(|t| matches!(t.state, TaskState::Running | TaskState::Validating))
                {
                    (Some(chain[running].clone()), chain.get(running + 1).cloned())
                } else if let Some(pending) = chain.iter().position(|t| {
                    matches!(
                        t.state,
                        TaskState::Blocked | TaskState::Queued | TaskState::Paused
                    )
                }) {
                    let anchor = if pending == 0 {
                        None
                    } else {
                        Some(chain[pending - 1].clone())
                    };
                    (anchor, Some(chain[pending].clone()))
                } else {
                    (chain.last().cloned(), None)
                }
            }
        };
        let ready = match &anchor {
            None => true,
            Some(pred) => is_satisfied(pred),
        };
        let state = if ready {
            TaskState::Queued
        } else {
            TaskState::Blocked
        };
        let id = allocate_task_id_tx(&mut tx).await?;
        if let Some(successor) = &successor {
            // Detach before insert so the unique predecessor index never
            // observes two successors pointing at the same anchor.
            sqlx::query("UPDATE tasks SET depends_on = NULL WHERE id = ?")
                .bind(&successor.id)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query(
            "INSERT INTO tasks
                (id, project_id, title, specification, state, submitted_at,
                 branch, depends_on, branch_inherited, executor_alias)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, 1, ?)",
        )
        .bind(&id)
        .bind(project_id)
        .bind(title)
        .bind(specification)
        .bind(state.as_str())
        .bind(&at)
        .bind(&branch)
        .bind(anchor.as_ref().map(|a| a.id.as_str()))
        .bind(executor_alias)
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO task_events (task_id, at, kind, detail) VALUES (?, ?, 'submitted', NULL)")
            .bind(&id)
            .bind(&at)
            .execute(&mut *tx)
            .await?;
        if let Some(successor) = &successor {
            sqlx::query(
                "UPDATE tasks
                 SET depends_on = ?,
                     state = CASE WHEN state = 'queued' THEN 'blocked' ELSE state END
                 WHERE id = ?",
            )
            .bind(&id)
            .bind(&successor.id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO task_events (task_id, at, kind, detail)
                 VALUES (?, ?, 'dependency_updated', ?)",
            )
            .bind(&successor.id)
            .bind(&at)
            .bind(format!(
                "predecessor changed from {} to {id}",
                successor.depends_on.as_deref().unwrap_or("none")
            ))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        self.get_task(&id)
            .await?
            .ok_or_else(|| FactoryError::user(format!("inserted task '{id}' disappeared")))
    }

    /// Insert a corrective task on the same inherited branch immediately
    /// before a failed task. The corrective task is executable while the
    /// original failure remains unresolved; the failed task keeps its state
    /// and history until explicitly retried or skipped.
    pub async fn insert_corrective_task(
        &self,
        failed_id: &str,
        title: &str,
        specification: &str,
    ) -> Result<TaskRecord> {
        self.insert_corrective_task_with_executor(failed_id, title, specification, None)
            .await
    }

    /// Atomically insert a corrective task before a failed task, persisting
    /// its assigned executor alias with its chain state.
    pub async fn insert_corrective_task_with_executor(
        &self,
        failed_id: &str,
        title: &str,
        specification: &str,
        executor_alias: Option<&str>,
    ) -> Result<TaskRecord> {
        let at = now_iso();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let (chain, index) = load_chain_tx(&mut tx, failed_id).await?;
        let failed = &chain[index];
        if !is_failed_task(failed) {
            return Err(FactoryError::TaskActionRejected {
                action: "insert fix".to_string(),
                task: failed_id.to_string(),
                state: display_state(failed),
                reason: "only failed tasks can receive a corrective task".to_string(),
            });
        }
        let branch = resolve_chain_branch(&chain)?;
        let predecessor = if index > 0 {
            Some(chain[index - 1].clone())
        } else {
            None
        };
        let ready = match &predecessor {
            None => true,
            Some(pred) => is_satisfied(pred),
        };
        let state = if ready {
            TaskState::Queued
        } else {
            TaskState::Blocked
        };
        let id = allocate_task_id_tx(&mut tx).await?;
        sqlx::query("UPDATE tasks SET depends_on = NULL WHERE id = ?")
            .bind(failed_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO tasks
                (id, project_id, title, specification, state, submitted_at,
                 branch, depends_on, branch_inherited, executor_alias)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, 1, ?)",
        )
        .bind(&id)
        .bind(&failed.project_id)
        .bind(title)
        .bind(specification)
        .bind(state.as_str())
        .bind(&at)
        .bind(&branch)
        .bind(predecessor.as_ref().map(|p| p.id.as_str()))
        .bind(executor_alias)
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO task_events (task_id, at, kind, detail) VALUES (?, ?, 'submitted', NULL)")
            .bind(&id)
            .bind(&at)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE tasks SET depends_on = ? WHERE id = ?")
            .bind(&id)
            .bind(failed_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO task_events (task_id, at, kind, detail)
             VALUES (?, ?, 'corrective_task_inserted', ?)",
        )
        .bind(failed_id)
        .bind(&at)
        .bind(format!("task {id} inserted before this failed task"))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get_task(&id)
            .await?
            .ok_or_else(|| FactoryError::user(format!("inserted task '{id}' disappeared")))
    }

    /// Explicitly skip a failed task and release its direct successor.
    /// Failure attempts and events remain intact.
    pub async fn skip_failed_task(&self, id: &str, detail: Option<&str>) -> Result<TaskRecord> {
        let at = now_iso();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let task = load_task_tx(&mut tx, id)
            .await?
            .ok_or_else(|| FactoryError::UnknownTask(id.to_string()))?;
        if !is_failed_task(&task) {
            return Err(FactoryError::TaskActionRejected {
                action: "skip".to_string(),
                task: id.to_string(),
                state: display_state(&task),
                reason: "only failed tasks can be skipped".to_string(),
            });
        }
        sqlx::query(
            "UPDATE tasks SET state = 'terminal', outcome = 'skipped'
             WHERE id = ? AND state IN ('failed', 'terminal')",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO task_events (task_id, at, kind, detail)
             VALUES (?, ?, 'recovery_skipped', ?)",
        )
        .bind(id)
        .bind(&at)
        .bind(detail.unwrap_or("failed task explicitly skipped"))
        .execute(&mut *tx)
        .await?;
        release_successor_tx(
            &mut tx,
            id,
            &at,
            &format!("predecessor {id} explicitly skipped"),
        )
        .await?;
        tx.commit().await?;
        self.get_task(id)
            .await?
            .ok_or_else(|| FactoryError::UnknownTask(id.to_string()))
    }

    /// Cancel all pending downstream tasks in the failed task's chain.
    /// Running tasks are never interrupted and completed history is kept.
    pub async fn cancel_downstream_tasks(&self, id: &str) -> Result<Vec<String>> {
        let at = now_iso();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let task = load_task_tx(&mut tx, id)
            .await?
            .ok_or_else(|| FactoryError::UnknownTask(id.to_string()))?;
        let mut cancelled = Vec::new();
        let mut seen = std::collections::HashSet::new();
        seen.insert(task.id.clone());
        let mut cursor: Option<String> =
            sqlx::query_scalar("SELECT id FROM tasks WHERE depends_on = ?")
                .bind(&task.id)
                .fetch_optional(&mut *tx)
                .await?;
        while let Some(next_id) = cursor {
            if !seen.insert(next_id.clone()) {
                break;
            }
            let next = load_task_tx(&mut tx, &next_id).await?.ok_or_else(|| {
                FactoryError::user(format!(
                    "dependency chain is inconsistent: missing task '{next_id}'"
                ))
            })?;
            cursor = sqlx::query_scalar("SELECT id FROM tasks WHERE depends_on = ?")
                .bind(&next_id)
                .fetch_optional(&mut *tx)
                .await?;
            if !matches!(
                next.state,
                TaskState::Blocked | TaskState::Queued | TaskState::Paused
            ) {
                continue;
            }
            let updated = sqlx::query(
                "UPDATE tasks SET state = 'terminal', outcome = 'cancelled', finished_at = ?
                 WHERE id = ? AND state IN ('blocked', 'queued', 'paused')",
            )
            .bind(&at)
            .bind(&next_id)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() > 0 {
                sqlx::query(
                    "INSERT INTO task_events (task_id, at, kind, detail)
                     VALUES (?, ?, 'recovery_cancelled', ?)",
                )
                .bind(&next_id)
                .bind(&at)
                .bind(format!(
                    "pending downstream task cancelled from '{}'",
                    task.id
                ))
                .execute(&mut *tx)
                .await?;
                cancelled.push(next_id);
            }
        }
        if !cancelled.is_empty() {
            sqlx::query(
                "INSERT INTO task_events (task_id, at, kind, detail)
                 VALUES (?, ?, 'remaining_cancelled', ?)",
            )
            .bind(&task.id)
            .bind(&at)
            .bind(cancelled.join(", "))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(cancelled)
    }

    /// Atomically claim the oldest eligible queued task (R20/R21/R32).
    ///
    /// The single UPDATE ... WHERE state='queued' statement is the atomic
    /// claim: concurrent pollers cannot both move the same row out of queued.
    pub async fn claim_next_task(&self) -> Result<Option<TaskRecord>> {
        if self.take_claim_failure() {
            return Err(FactoryError::Db(sqlx::Error::PoolClosed));
        }
        if self.take_claim_slowdown() {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        // Eligibility is enforced atomically under BEGIN IMMEDIATE:
        // - a blocked or queued follow-up runs only after its predecessor
        //   completed successfully or was explicitly skipped;
        // - at most one task per project branch may be running/validating,
        //   so competing claimers can never execute two tasks on one branch.
        let sql = format!(
            "SELECT {TASK_COLUMNS} FROM tasks t
             WHERE t.state = 'queued'
               AND (
                   t.depends_on IS NULL
                   OR EXISTS (
                       SELECT 1 FROM tasks p
                       WHERE p.id = t.depends_on
                         AND (
                             p.state = 'completed'
                             OR p.outcome = 'SUCCEEDED'
                             OR p.outcome = 'succeeded'
                             OR p.outcome = 'skipped'
                             OR p.outcome LIKE 'completed%'
                         )
                   )
               )
               AND (
                   t.branch IS NULL
                   OR NOT EXISTS (
                       SELECT 1 FROM tasks a
                       WHERE a.project_id = t.project_id
                         AND a.branch = t.branch
                         AND a.state IN ('running', 'validating')
                   )
               )
             ORDER BY t.submitted_at, t.id LIMIT 1"
        );
        let row = sqlx::query_as::<_, TaskRow>(sqlx::AssertSqlSafe(sql))
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };
        let at = now_iso();
        let next_generation = row.claim_generation + 1;
        let updated = sqlx::query(
            "UPDATE tasks SET state = 'running', started_at = ?,
                    claim_generation = claim_generation + 1
             WHERE id = ? AND state = 'queued'",
        )
        .bind(&at)
        .bind(&row.id)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            // Lost the race to another claimer; try again on the next poll.
            tx.commit().await?;
            return Ok(None);
        }
        sqlx::query("INSERT INTO task_events (task_id, at, kind, detail) VALUES (?, ?, 'claimed', NULL)")
            .bind(&row.id)
            .bind(&at)
            .execute(&mut *tx)
            .await?;
        self.enqueue_notification(&mut tx, &row.id, "running").await?;
        tx.commit().await?;
        let mut rec = row.into_record();
        rec.state = TaskState::Running;
        rec.started_at = Some(at);
        rec.claim_generation = next_generation;
        Ok(Some(rec))
    }

    /// Make the next `count` `claim_next_task` calls fail with a transient
    /// storage error (test-only seam for R9 regression coverage).
    pub fn fail_next_claims(&self, count: i64) {
        self.fail_claims
            .store(count, std::sync::atomic::Ordering::SeqCst);
    }

    fn take_claim_failure(&self) -> bool {
        use std::sync::atomic::Ordering;
        let remaining = self.fail_claims.load(Ordering::SeqCst);
        remaining > 0
            && self
                .fail_claims
                .compare_exchange(remaining, remaining - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
    }

    /// Make the next `count` `claim_next_task` calls sleep 200 ms before
    /// touching the database (test-only seam for in-flight-claim shutdown).
    pub fn slow_next_claims(&self, count: i64) {
        self.slow_claims
            .store(count, std::sync::atomic::Ordering::SeqCst);
    }

    fn take_claim_slowdown(&self) -> bool {
        use std::sync::atomic::Ordering;
        let remaining = self.slow_claims.load(Ordering::SeqCst);
        remaining > 0
            && self
                .slow_claims
                .compare_exchange(remaining, remaining - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
    }

    /// Transition a task state, validating against the R19 table.
    pub async fn transition(
        &self,
        id: &str,
        from: TaskState,
        to: TaskState,
        detail: Option<&str>,
    ) -> Result<()> {
        crate::task::check_transition(from, to)?;
        let at = now_iso();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let updated = sqlx::query("UPDATE tasks SET state = ? WHERE id = ? AND state = ?")
            .bind(to.as_str())
            .bind(id)
            .bind(from.as_str())
            .execute(&mut *tx)
            .await?;
        if updated.rows_affected() == 0 {
            let current = self.get_task(id).await?;
            tx.commit().await?;
            return match current {
                Some(t) => Err(FactoryError::user(format!(
                    "task {id} is no longer in state {} (now {})",
                    from.as_str(),
                    t.state.as_str()
                ))),
                None => Err(FactoryError::UnknownTask(id.to_string())),
            };
        }
        sqlx::query(
            "INSERT INTO task_events (task_id, at, kind, detail) VALUES (?, ?, ?, ?)",
        )
        .bind(id)
        .bind(&at)
        .bind(format!("state_{}", to.as_str()))
        .bind(detail)
        .execute(&mut *tx)
        .await?;
        let (outcome, generation): (Option<String>, i64) =
            sqlx::query_as("SELECT outcome, claim_generation FROM tasks WHERE id = ?")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        if let Some(event) = notification_event_for(to, outcome.as_deref()) {
            if matches!(event, "completed" | "failed" | "interrupted") {
                self.enqueue_terminal_notification(&mut tx, id, event, generation)
                    .await?;
            } else {
                self.enqueue_notification(&mut tx, id, event).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    /// Owner lifecycle transition (pause/resume/retry): validate against the
    /// R19 table, flip the state atomically from `from`, record the event and
    /// enqueue the `event` notification (when configured) in one transaction.
    async fn lifecycle_transition(
        &self,
        id: &str,
        from: TaskState,
        to: TaskState,
        detail: Option<&str>,
        event: Option<&str>,
    ) -> Result<TaskRecord> {
        crate::task::check_transition(from, to)?;
        let at = now_iso();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let updated = sqlx::query("UPDATE tasks SET state = ? WHERE id = ? AND state = ?")
            .bind(to.as_str())
            .bind(id)
            .bind(from.as_str())
            .execute(&mut *tx)
            .await?;
        if updated.rows_affected() == 0 {
            let current = self.get_task(id).await?;
            tx.commit().await?;
            return match current {
                Some(t) => Err(FactoryError::user(format!(
                    "task {id} is no longer in state {} (now {})",
                    from.as_str(),
                    t.state.as_str()
                ))),
                None => Err(FactoryError::UnknownTask(id.to_string())),
            };
        }
        sqlx::query(
            "INSERT INTO task_events (task_id, at, kind, detail) VALUES (?, ?, ?, ?)",
        )
        .bind(id)
        .bind(&at)
        .bind(format!("state_{}", to.as_str()))
        .bind(detail)
        .execute(&mut *tx)
        .await?;
        if let Some(event) = event {
            self.enqueue_notification(&mut tx, id, event).await?;
        }
        tx.commit().await?;
        self.get_task(id)
            .await?
            .ok_or_else(|| FactoryError::UnknownTask(id.to_string()))
    }

    /// Pause a queued or running task: `state` -> paused. The scheduler
    /// skips paused tasks; the workspace, branch and changes stay in place.
    pub async fn pause_task(&self, id: &str, detail: Option<&str>) -> Result<TaskRecord> {
        let task = self
            .get_task(id)
            .await?
            .ok_or_else(|| FactoryError::UnknownTask(id.to_string()))?;
        if !matches!(
            task.state,
            TaskState::Queued | TaskState::Running | TaskState::Validating
        ) {
            return Err(FactoryError::TaskActionRejected {
                action: "pause".to_string(),
                task: id.to_string(),
                state: task.state.as_str().to_string(),
                reason: "only queued, running or validating tasks can be paused".to_string(),
            });
        }
        self.lifecycle_transition(id, task.state, TaskState::Paused, detail, Some("paused"))
            .await
    }

    /// Resume a paused task: paused -> queued, reusing its workspace.
    pub async fn resume_task(&self, id: &str, detail: Option<&str>) -> Result<TaskRecord> {
        let task = self
            .get_task(id)
            .await?
            .ok_or_else(|| FactoryError::UnknownTask(id.to_string()))?;
        if task.state != TaskState::Paused {
            return Err(FactoryError::TaskActionRejected {
                action: "resume".to_string(),
                task: id.to_string(),
                state: task.state.as_str().to_string(),
                reason: "only paused tasks can be resumed".to_string(),
            });
        }
        self.lifecycle_transition(id, TaskState::Paused, TaskState::Queued, detail, Some("resumed"))
            .await
    }

    /// Retry a failed task: failed -> queued on the same branch. Clears the
    /// previous attempt's result columns (failure metadata, timestamps,
    /// validation and output tail) while preserving identity, specification,
    /// branch, commit and workspace refs.
    pub async fn retry_task(&self, id: &str, detail: Option<&str>) -> Result<TaskRecord> {
        let at = now_iso();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let task = load_task_tx(&mut tx, id)
            .await?
            .ok_or_else(|| FactoryError::UnknownTask(id.to_string()))?;
        // Failed tasks rest at `terminal` with a recorded outcome (R17);
        // the raw `failed` state only exists transiently inside finish.
        if !is_failed_task(&task) {
            return Err(FactoryError::TaskActionRejected {
                action: "retry".to_string(),
                task: id.to_string(),
                state: display_state(&task),
                reason: "only failed tasks can be retried".to_string(),
            });
        }
        if let Some(pred_id) = task.depends_on.as_deref() {
            let pred = load_task_tx(&mut tx, pred_id).await?.ok_or_else(|| {
                FactoryError::user(format!(
                    "predecessor task '{pred_id}' is missing; refusing to retry task {id}"
                ))
            })?;
            if !is_satisfied(&pred) {
                return Err(FactoryError::TaskActionRejected {
                    action: "retry".to_string(),
                    task: id.to_string(),
                    state: display_state(&task),
                    reason: format!(
                        "predecessor '{pred_id}' is {} and must complete or be skipped first",
                        display_state(&pred)
                    ),
                });
            }
        }
        let from = task.state;
        let updated = sqlx::query(
            "UPDATE tasks SET state = 'queued', outcome = NULL, failure_stage = NULL,
                    failure_detail = NULL, started_at = NULL, finished_at = NULL,
                    validation_json = NULL, executor_output_tail = NULL,
                    attempts_used = 0, max_attempts = NULL, session_id = NULL
             WHERE id = ? AND state = ?",
        )
        .bind(id)
        .bind(from.as_str())
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            let current = self.get_task(id).await?;
            tx.commit().await?;
            return match current {
                Some(t) => Err(FactoryError::TaskConflict {
                    action: "retry".to_string(),
                    task: id.to_string(),
                    expected: t.state.as_str().to_string(),
                }),
                None => Err(FactoryError::UnknownTask(id.to_string())),
            };
        }
        sqlx::query(
            "INSERT INTO task_events (task_id, at, kind, detail)
             VALUES (?1, ?2, 'manual_retry', ?3), (?1, ?2, 'state_queued', ?3)",
        )
        .bind(id)
        .bind(&at)
        .bind(detail)
        .execute(&mut *tx)
        .await?;
        self.enqueue_notification(&mut tx, id, "retried").await?;
        tx.commit().await?;
        self.get_task(id)
            .await?
            .ok_or_else(|| FactoryError::UnknownTask(id.to_string()))
    }

    /// Atomically move a task into the transient `discarding` marker from
    /// `from`; a mismatch means the task changed concurrently.
    pub async fn begin_discard(&self, id: &str, from: TaskState) -> Result<()> {
        let updated = sqlx::query("UPDATE tasks SET state = 'discarding' WHERE id = ? AND state = ?")
            .bind(id)
            .bind(from.as_str())
            .execute(&self.pool)
            .await?;
        if updated.rows_affected() == 0 {
            let current = self.get_task(id).await?;
            return match current {
                Some(t) => Err(FactoryError::TaskConflict {
                    action: "discard".to_string(),
                    task: id.to_string(),
                    expected: t.state.as_str().to_string(),
                }),
                None => Err(FactoryError::UnknownTask(id.to_string())),
            };
        }
        Ok(())
    }

    /// Undo `begin_discard` when Git cleanup failed before the DB deletion.
    pub async fn restore_state(&self, id: &str, to: TaskState) -> Result<()> {
        sqlx::query("UPDATE tasks SET state = ? WHERE id = ? AND state = 'discarding'")
            .bind(to.as_str())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Delete a task with its notifications and events in one transaction
    /// (no retained discarded state).
    pub async fn delete_task(&self, id: &str) -> Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("DELETE FROM notifications WHERE task_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM task_events WHERE task_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM task_attempts WHERE task_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM task_log_events WHERE task_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM legacy_log_migrations WHERE task_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "DELETE FROM advisor_repairs WHERE run_id IN (SELECT id FROM advisor_runs WHERE task_id = ?)",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM advisor_decisions WHERE run_id IN (SELECT id FROM advisor_runs WHERE task_id = ?)",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM advisor_findings WHERE run_id IN (SELECT id FROM advisor_runs WHERE task_id = ?)",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM advisor_reviews WHERE run_id IN (SELECT id FROM advisor_runs WHERE task_id = ?)",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM advisor_runs WHERE task_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let deleted = sqlx::query("DELETE FROM tasks WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        if deleted.rows_affected() == 0 {
            tx.commit().await?;
            return Err(FactoryError::UnknownTask(id.to_string()));
        }
        tx.commit().await?;
        Ok(())
    }

    /// Record final evidence for a result state and move it to Terminal in
    /// one transaction (R5). A concurrent owner pause/discard or stale
    /// execution (see [`Store::finish_owned`]) is never overwritten (R7/R8).
    #[allow(clippy::too_many_arguments)]
    pub async fn finish(
        &self,
        id: &str,
        result: TaskState,
        outcome: Option<&str>,
        failure: Option<(Stage, &str)>,
        evidence: Option<&TaskEvidence>,
    ) -> Result<()> {
        self.finish_inner(id, None, result, outcome, failure, evidence, None)
            .await
            .map(|_| ())
    }

    /// Finalize a task only while the execution identified by
    /// `claim_generation` still owns it in a running/validating state.
    /// Missing/deleted tasks, generation mismatches and any state other than
    /// running/validating return `Rejected` and write nothing: no failure
    /// events and no notifications (R7/R8). `Committed` is returned only
    /// after the result/terminal transaction has committed.
    #[allow(clippy::too_many_arguments)]
    pub async fn finish_owned(
        &self,
        id: &str,
        claim_generation: i64,
        result: TaskState,
        outcome: Option<&str>,
        failure: Option<(Stage, &str)>,
        evidence: Option<&TaskEvidence>,
    ) -> Result<FinalizationOutcome> {
        self.finish_inner(id, Some(claim_generation), result, outcome, failure, evidence, None)
            .await
    }

    /// Publish the final redacted log and execution result in one commit so
    /// a follower that observes Terminal can safely stop after its last drain.
    pub(crate) async fn finish_success_owned(
        &self,
        id: &str,
        claim_generation: i64,
        evidence: &TaskEvidence,
        attempt: u32,
        redacted_payload: Value,
    ) -> Result<FinalizationOutcome> {
        self.finish_inner(
            id,
            Some(claim_generation),
            TaskState::Completed,
            Some("SUCCEEDED"),
            None,
            Some(evidence),
            Some((attempt, redacted_payload)),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_inner(
        &self,
        id: &str,
        expected_generation: Option<i64>,
        result: TaskState,
        outcome: Option<&str>,
        failure: Option<(Stage, &str)>,
        evidence: Option<&TaskEvidence>,
        success_log: Option<(u32, Value)>,
    ) -> Result<FinalizationOutcome> {
        if !result.is_result() {
            return Err(FactoryError::user(format!(
                "{:?} is not a result state",
                result
            )));
        }
        let at = now_iso();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let current: Option<(String, i64)> = sqlx::query_as(
            "SELECT state, claim_generation FROM tasks WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((state_str, generation)) = current else {
            tx.commit().await?;
            tracing::info!("task {} {} rejected: task deleted", id, result.as_str());
            return Ok(FinalizationOutcome::Rejected);
        };
        let state = TaskState::parse(&state_str)?;
        if let Some(expected) = expected_generation {
            if generation != expected
                || !matches!(state, TaskState::Running | TaskState::Validating)
            {
                tx.commit().await?;
                tracing::info!(
                    "task {} {} rejected: state is {} (generation {} vs {})",
                    id,
                    result.as_str(),
                    state.as_str(),
                    generation,
                    expected
                );
                return Ok(FinalizationOutcome::Rejected);
            }
        } else {
            if matches!(state, TaskState::Paused | TaskState::Discarding) {
                tx.commit().await?;
                tracing::info!(
                    "task {} {} skipped: state is {}",
                    id,
                    result.as_str(),
                    state.as_str()
                );
                return Ok(FinalizationOutcome::Rejected);
            }
            if state == TaskState::Terminal {
                tx.commit().await?;
                return Ok(FinalizationOutcome::Rejected);
            }
            if state.is_result() {
                // Recover an interrupted prior finalization without
                // duplicating its result event or notification (R5).
                terminalize_result(&mut tx, id, &at).await?;
                tx.commit().await?;
                return Ok(FinalizationOutcome::Committed);
            }
            if result == TaskState::Withdrawn
                && !matches!(state, TaskState::Queued | TaskState::Blocked)
            {
                tx.commit().await?;
                tracing::info!(
                    "task {} {} skipped: state is {}",
                    id,
                    result.as_str(),
                    state.as_str()
                );
                return Ok(FinalizationOutcome::Rejected);
            }
        }
        let updated = sqlx::query(
            "UPDATE tasks SET state = ?, finished_at = ?, outcome = ?,
                    failure_stage = ?, failure_detail = ?,
                    branch = COALESCE(?, branch),
                    commit_ref = COALESCE(?, commit_ref),
                    workspace_path = COALESCE(?, workspace_path),
                    validation_json = COALESCE(?, validation_json),
                    executor_output_tail = COALESCE(?, executor_output_tail)
             WHERE id = ? AND state = ? AND claim_generation = ?",
        )
        .bind(result.as_str())
        .bind(&at)
        .bind(outcome)
        .bind(failure.map(|(s, _)| s.as_str()))
        .bind(failure.map(|(_, d)| d.to_string()))
        .bind(evidence.and_then(|e| e.branch.as_deref()))
        .bind(evidence.and_then(|e| e.commit.as_deref()))
        .bind(evidence.and_then(|e| e.workspace_path.as_deref()))
        .bind(evidence.and_then(|e| e.validation_json.as_deref()))
        .bind(evidence.and_then(|e| e.executor_output_tail.as_deref()))
        .bind(id)
        .bind(&state_str)
        .bind(generation)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            tx.commit().await?;
            return Ok(FinalizationOutcome::Rejected);
        }
        sqlx::query(
            "INSERT INTO task_events (task_id, at, kind, detail) VALUES (?, ?, ?, ?)",
        )
        .bind(id)
        .bind(&at)
        .bind(format!("result_{}", result.as_str()))
        .bind(failure.map(|(s, d)| format!("{}: {}", s.as_str(), d)))
        .execute(&mut *tx)
        .await?;
        if let Some(event) = notification_event_for(result, outcome) {
            self.enqueue_terminal_notification(&mut tx, id, event, generation)
                .await?;
        }
        if let Some((attempt, payload)) = success_log {
            // The reporter has drained. Allocate the next sequence under the
            // same BEGIN IMMEDIATE that checked ownership, including on retry.
            sqlx::query(
                "INSERT INTO task_log_events (task_id, seq, attempt, timestamp, kind, stream, payload)
                 SELECT ?, COALESCE(MAX(seq), 0) + 1, ?, ?, ?, NULL, ?
                 FROM task_log_events WHERE task_id = ?",
            )
            .bind(id)
            .bind(i64::from(attempt))
            .bind(now_iso_millis())
            .bind(LogKind::TaskFinished.as_str())
            .bind(payload.to_string())
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        // Result states transition to Terminal in the same transaction, so
        // cancellation can never strand a task in an intermediate result
        // state (R5).
        terminalize_result(&mut tx, id, &at).await?;
        // Automatic progression: only a successful completion releases the
        // direct successor. Failed and withdrawn predecessors keep downstream
        // tasks blocked until an explicit recovery action.
        if result == TaskState::Completed {
            release_successor_tx(
                &mut tx,
                id,
                &at,
                &format!("predecessor {id} completed successfully"),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(FinalizationOutcome::Committed)
    }

    /// Append an execution evidence event without changing state.
    pub async fn record_event(&self, id: &str, kind: &str, detail: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO task_events (task_id, at, kind, detail) VALUES (?, ?, ?, ?)",
        )
        .bind(id)
        .bind(now_iso())
        .bind(kind)
        .bind(detail)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Append an event only while the claiming execution still owns the
    /// task (or has just finalized it in the same generation).
    pub async fn record_event_owned(
        &self,
        id: &str,
        claim_generation: i64,
        kind: &str,
        detail: &str,
    ) -> Result<bool> {
        let updated = sqlx::query(
            "INSERT INTO task_events (task_id, at, kind, detail)
             SELECT ?, ?, ?, ?
             WHERE EXISTS (
                 SELECT 1 FROM tasks
                 WHERE id = ? AND claim_generation = ?
                   AND state IN ('running', 'validating', 'terminal')
             )",
        )
        .bind(id)
        .bind(now_iso())
        .bind(kind)
        .bind(detail)
        .bind(id)
        .bind(claim_generation)
        .execute(&self.pool)
        .await?;
        Ok(updated.rows_affected() > 0)
    }

    pub(crate) async fn was_retried(&self, id: &str) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM task_events WHERE task_id = ? AND kind = 'manual_retry')",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn task_events(&self, id: &str) -> Result<Vec<TaskEvent>> {
        let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT task_id, at, kind, detail FROM task_events WHERE task_id = ? ORDER BY id",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(task_id, at, kind, detail)| TaskEvent {
                task_id,
                at,
                kind,
                detail,
            })
            .collect())
    }

    /// Reconcile interrupted executions after a worker restart (R23).
    ///
    /// Tasks left in running/validating by an interrupted worker are marked
    /// failed with an explicit interrupted-execution stage detail; they are
    /// never silently completed or automatically re-queued. Acquiring the
    /// per-task lock also waits for any live Git mutation process tree from
    /// the dead worker, so interrupted reconciliation cannot transfer
    /// ownership while an old operation can still mutate Git resources.
    pub async fn reconcile_interrupted(&self) -> Result<Vec<TaskRecord>> {
        // Recover tasks stranded in a result state without re-emitting their
        // result event, notification or a duplicate terminal transition (R5).
        let stranded: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM tasks
             WHERE state IN ('completed', 'failed', 'withdrawn')
             ORDER BY submitted_at, id",
        )
        .fetch_all(&self.pool)
        .await?;
        for id in stranded {
            let at = now_iso();
            let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            terminalize_result(&mut tx, &id, &at).await?;
            tx.commit().await?;
        }
        let sql = format!(
            "SELECT {TASK_COLUMNS} FROM tasks
             WHERE state IN ('running', 'validating') ORDER BY submitted_at, id"
        );
        let rows = sqlx::query_as::<_, TaskRow>(sqlx::AssertSqlSafe(sql))
            .fetch_all(&self.pool)
            .await?;
        let mut interrupted = Vec::new();
        for row in rows {
            let rec = row.into_record();
            let _lock = crate::task_lock::TaskLock::acquire(&rec.id).await?;
            let outcome = self
                .finish_owned(
                    &rec.id,
                    rec.claim_generation,
                    TaskState::Failed,
                    Some("interrupted"),
                    Some((Stage::Execution, "worker interrupted during execution")),
                    None,
                )
                .await?;
            self.mark_interrupted_advisor_reviews(&rec.id).await?;
            if outcome == FinalizationOutcome::Committed {
                if let Some(mut t) = self.get_task(&rec.id).await? {
                    if t.state == TaskState::Terminal
                        && t.outcome.as_deref() == Some("interrupted")
                    {
                        t.state = TaskState::Failed; // report pre-terminal view
                        interrupted.push(t);
                    }
                }
            }
        }
        Ok(interrupted)
    }

    /// Persist workspace/branch evidence while a task is running.
    pub async fn set_workspace(&self, id: &str, workspace: &str, branch: &str) -> Result<()> {
        sqlx::query("UPDATE tasks SET workspace_path = ?, branch = ? WHERE id = ?")
            .bind(workspace)
            .bind(branch)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Resolve and persist the legacy executor alias for a historical task
    /// that has no recorded alias. Only the current claiming execution may
    /// assign it, and an existing alias is never overwritten.
    pub async fn set_executor_alias_owned(
        &self,
        id: &str,
        claim_generation: i64,
        alias: &str,
    ) -> Result<bool> {
        let updated = sqlx::query(
            "UPDATE tasks SET executor_alias = ?
             WHERE id = ? AND claim_generation = ?
               AND state IN ('running', 'validating')
               AND executor_alias IS NULL",
        )
        .bind(alias)
        .bind(id)
        .bind(claim_generation)
        .execute(&self.pool)
        .await?;
        Ok(updated.rows_affected() > 0)
    }

    /// Persist workspace/branch evidence only while the current execution
    /// owns the task.
    pub async fn set_workspace_owned(
        &self,
        id: &str,
        claim_generation: i64,
        workspace: &str,
        branch: &str,
    ) -> Result<bool> {
        let updated = sqlx::query(
            "UPDATE tasks SET workspace_path = ?, branch = ?
             WHERE id = ? AND claim_generation = ?
               AND state IN ('running', 'validating')",
        )
        .bind(workspace)
        .bind(branch)
        .bind(id)
        .bind(claim_generation)
        .execute(&self.pool)
        .await?;
        Ok(updated.rows_affected() > 0)
    }

    pub async fn set_validating(&self, id: &str) -> Result<()> {
        self.transition(id, TaskState::Running, TaskState::Validating, None)
            .await
    }

    /// Move running -> validating only when the current execution still owns
    /// the task. Returns false when a concurrent owner action or newer
    /// execution superseded this pipeline.
    pub async fn set_validating_owned(
        &self,
        id: &str,
        claim_generation: i64,
    ) -> Result<bool> {
        let at = now_iso();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let updated = sqlx::query(
            "UPDATE tasks SET state = 'validating'
             WHERE id = ? AND state = 'running' AND claim_generation = ?",
        )
        .bind(id)
        .bind(claim_generation)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            tx.commit().await?;
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO task_events (task_id, at, kind, detail) VALUES (?, ?, 'state_validating', NULL)",
        )
        .bind(id)
        .bind(&at)
        .execute(&mut *tx)
        .await?;
        let outcome: Option<String> =
            sqlx::query_scalar("SELECT outcome FROM tasks WHERE id = ?")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        if let Some(event) =
            notification_event_for(TaskState::Validating, outcome.as_deref())
        {
            self.enqueue_notification(&mut tx, id, event).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Return from validation to running for another automatic repair attempt.
    /// Returns false when the task is no longer validating (for example it was
    /// paused or discarded concurrently).
    pub async fn set_running_for_repair(&self, id: &str, detail: &str) -> Result<bool> {
        let at = now_iso();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let updated =
            sqlx::query("UPDATE tasks SET state = 'running' WHERE id = ? AND state = 'validating'")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        if updated.rows_affected() == 0 {
            tx.commit().await?;
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO task_events (task_id, at, kind, detail) VALUES (?, ?, 'state_running', ?)",
        )
        .bind(id)
        .bind(&at)
        .bind(detail)
        .execute(&mut *tx)
        .await?;
        self.enqueue_advisory_changes_requested(&mut tx, id).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Owned variant of [`Store::set_running_for_repair`].
    pub async fn set_running_for_repair_owned(
        &self,
        id: &str,
        claim_generation: i64,
        detail: &str,
    ) -> Result<bool> {
        let at = now_iso();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let updated = sqlx::query(
            "UPDATE tasks SET state = 'running'
             WHERE id = ? AND state = 'validating' AND claim_generation = ?",
        )
        .bind(id)
        .bind(claim_generation)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            tx.commit().await?;
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO task_events (task_id, at, kind, detail) VALUES (?, ?, 'state_running', ?)",
        )
        .bind(id)
        .bind(&at)
        .bind(detail)
        .execute(&mut *tx)
        .await?;
        self.enqueue_advisory_changes_requested(&mut tx, id).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Persist one completed attempt and advance the current attempt budget.
    /// Skipped when the task was paused or discarded concurrently.
    pub async fn record_attempt(&self, attempt: &NewAttempt) -> Result<()> {
        self.record_attempt_inner(attempt, None).await?;
        Ok(())
    }

    /// Persist an attempt only while the claiming execution still owns the
    /// task row; returns false when the write was rejected as stale/owner
    /// superseded (R7/R8).
    pub async fn record_attempt_owned(
        &self,
        attempt: &NewAttempt,
        claim_generation: i64,
    ) -> Result<bool> {
        self.record_attempt_inner(attempt, Some(claim_generation)).await
    }

    async fn record_attempt_inner(
        &self,
        attempt: &NewAttempt,
        expected_generation: Option<i64>,
    ) -> Result<bool> {
        let at = now_iso();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let current: Option<(String, i64)> = sqlx::query_as(
            "SELECT state, claim_generation FROM tasks WHERE id = ?",
        )
        .bind(&attempt.task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((state_str, generation)) = current else {
            tx.commit().await?;
            return Ok(false);
        };
        let state = TaskState::parse(&state_str)?;
        if let Some(expected) = expected_generation {
            if generation != expected
                || !matches!(state, TaskState::Running | TaskState::Validating)
            {
                tx.commit().await?;
                return Ok(false);
            }
        } else if matches!(state, TaskState::Paused | TaskState::Discarding) {
            tx.commit().await?;
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO task_attempts
                (task_id, attempt_number, started_at, finished_at, executor_success,
                 exit_code, timed_out, output_tail,
                 validation_verdict, validation_json, session_id, outcome, error_detail)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&attempt.task_id)
        .bind(attempt.attempt_number as i64)
        .bind(&attempt.started_at)
        .bind(&attempt.finished_at)
        .bind(attempt.executor_success.map(|b| if b { 1i64 } else { 0i64 }))
        .bind(attempt.exit_code.map(|c| c as i64))
        .bind(if attempt.timed_out { 1i64 } else { 0i64 })
        .bind(&attempt.output_tail)
        .bind(&attempt.validation_verdict)
        .bind(&attempt.validation_json)
        .bind(&attempt.session_id)
        .bind(&attempt.outcome)
        .bind(&attempt.error_detail)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE tasks SET attempts_used = ?, max_attempts = ?,
                    session_id = COALESCE(?, session_id),
                    validation_json = COALESCE(?, validation_json),
                    executor_output_tail = COALESCE(?, executor_output_tail)
             WHERE id = ?",
        )
        .bind(attempt.attempt_number as i64)
        .bind(attempt.max_attempts as i64)
        .bind(&attempt.session_id)
        .bind(&attempt.validation_json)
        .bind(&attempt.output_tail)
        .bind(&attempt.task_id)
        .execute(&mut *tx)
        .await?;
        let detail = format!(
            "attempt {}/{}: {}{}{}",
            attempt.attempt_number,
            attempt.max_attempts,
            attempt.outcome,
            attempt
                .validation_verdict
                .as_deref()
                .map(|v| format!(", validation {v}"))
                .unwrap_or_default(),
            attempt
                .error_detail
                .as_deref()
                .map(|d| format!(" — {d}"))
                .unwrap_or_default()
        );
        sqlx::query(
            "INSERT INTO task_events (task_id, at, kind, detail) VALUES (?, ?, 'attempt_finished', ?)",
        )
        .bind(&attempt.task_id)
        .bind(&at)
        .bind(&detail)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE advisor_repairs
             SET finished_at = ?, attempt_outcome = ?,
                 validation_verdict = ?, error_detail = ?
             WHERE finished_at IS NULL AND attempt_number = ?
               AND run_id = (
                   SELECT id FROM advisor_runs
                   WHERE task_id = ? ORDER BY run_number DESC LIMIT 1
               )",
        )
        .bind(&attempt.finished_at)
        .bind(&attempt.outcome)
        .bind(&attempt.validation_verdict)
        .bind(&attempt.error_detail)
        .bind(attempt.attempt_number as i64)
        .bind(&attempt.task_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Complete attempt history for a task in chronological order.
    pub async fn task_attempts(&self, id: &str) -> Result<Vec<TaskAttempt>> {
        let rows = sqlx::query_as::<_, AttemptRow>(
            "SELECT id, task_id, attempt_number, started_at, finished_at,
                    executor_success, exit_code, timed_out, permission_denied,
                    output_tail, validation_verdict, validation_json, session_id,
                    outcome, error_detail
             FROM task_attempts WHERE task_id = ? ORDER BY id",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(AttemptRow::into_record).collect())
    }

    // ----- Advisor review records -----

    /// Run number for the task's current manual-retry cycle. Pause/resume
    /// keeps the same run; each manual retry starts a fresh run.
    pub async fn advisor_run_number(&self, task_id: &str) -> Result<u32> {
        let retries: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM task_events WHERE task_id = ? AND kind = 'manual_retry'",
        )
        .bind(task_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(retries.max(0) as u32 + 1)
    }

    /// Fetch or create the Advisor run for one task retry cycle. Existing
    /// runs keep their recorded identity and policy snapshot.
    #[allow(clippy::too_many_arguments)]
    pub async fn get_or_create_advisor_run(
        &self,
        task_id: &str,
        run_number: u32,
        status: &str,
        reviewer_alias: Option<&str>,
        policy_json: &str,
        max_rounds: u32,
        strict: bool,
        spec_identity: &str,
    ) -> Result<AdvisorRun> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let existing = sqlx::query_as::<_, AdvisorRunRow>(
            "SELECT id, run_uid, task_id, run_number, status, reviewer_alias, policy_json,
                    max_rounds, strict, exhaustion_cause, spec_identity, started_at, finished_at
             FROM advisor_runs WHERE task_id = ? AND run_number = ?",
        )
        .bind(task_id)
        .bind(run_number as i64)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = existing {
            tx.commit().await?;
            return Ok(row.into_record());
        }
        let run_uid = format!("{task_id}#run-{run_number}");
        let started_at = now_iso();
        sqlx::query(
            "INSERT INTO advisor_runs
                (run_uid, task_id, run_number, status, reviewer_alias, policy_json,
                 max_rounds, strict, spec_identity, started_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&run_uid)
        .bind(task_id)
        .bind(run_number as i64)
        .bind(status)
        .bind(reviewer_alias)
        .bind(policy_json)
        .bind(max_rounds as i64)
        .bind(if strict { 1_i64 } else { 0_i64 })
        .bind(spec_identity)
        .bind(&started_at)
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query_as::<_, AdvisorRunRow>(
            "SELECT id, run_uid, task_id, run_number, status, reviewer_alias, policy_json,
                    max_rounds, strict, exhaustion_cause, spec_identity, started_at, finished_at
             FROM advisor_runs WHERE task_id = ? AND run_number = ?",
        )
        .bind(task_id)
        .bind(run_number as i64)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row.into_record())
    }

    pub async fn advisor_run_for_task(
        &self,
        task_id: &str,
        run_number: u32,
    ) -> Result<Option<AdvisorRun>> {
        let row = sqlx::query_as::<_, AdvisorRunRow>(
            "SELECT id, run_uid, task_id, run_number, status, reviewer_alias, policy_json,
                    max_rounds, strict, exhaustion_cause, spec_identity, started_at, finished_at
             FROM advisor_runs WHERE task_id = ? AND run_number = ?",
        )
        .bind(task_id)
        .bind(run_number as i64)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(AdvisorRunRow::into_record))
    }

    /// Record the start of one Advisor invocation only while the current
    /// execution owns the task.
    pub async fn start_advisor_review(
        &self,
        expected_generation: i64,
        task_id: &str,
        start: &NewAdvisorReviewStart,
    ) -> Result<Option<i64>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let owned: Option<i64> = sqlx::query_scalar(
            "SELECT claim_generation FROM tasks
             WHERE id = ? AND claim_generation = ?
               AND state IN ('running', 'validating')",
        )
        .bind(task_id)
        .bind(expected_generation)
        .fetch_optional(&mut *tx)
        .await?;
        if owned.is_none() {
            tx.commit().await?;
            return Ok(None);
        }
        let inserted = sqlx::query(
            "INSERT INTO advisor_reviews
                (run_id, round_number, mode, attempt_number, started_at, status,
                 candidate_identity, spec_identity, validation_json, context_json,
                 repair_context_json)
             VALUES (?, ?, ?, ?, ?, 'started', ?, ?, ?, ?, ?)",
        )
        .bind(start.run_id)
        .bind(start.round_number as i64)
        .bind(&start.mode)
        .bind(start.attempt_number as i64)
        .bind(&start.started_at)
        .bind(&start.candidate_identity)
        .bind(&start.spec_identity)
        .bind(&start.validation_json)
        .bind(&start.context_json)
        .bind(&start.repair_context_json)
        .execute(&mut *tx)
        .await?;
        let id = inserted.last_insert_rowid();
        self.enqueue_advisory_started(
            &mut tx,
            task_id,
            start.round_number,
            start.attempt_number,
        )
        .await?;
        tx.commit().await?;
        Ok(Some(id))
    }

    /// Atomically publish one valid completed review: review row, new
    /// findings, decisions, resolved statuses and run state are committed
    /// only while the current execution still owns the task.
    pub async fn complete_advisor_review(
        &self,
        expected_generation: i64,
        task_id: &str,
        completion: &AdvisorReviewCompletion,
    ) -> Result<bool> {
        let at = now_iso();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let owned: Option<i64> = sqlx::query_scalar(
            "SELECT claim_generation FROM tasks
             WHERE id = ? AND claim_generation = ?
               AND state IN ('running', 'validating')",
        )
        .bind(task_id)
        .bind(expected_generation)
        .fetch_optional(&mut *tx)
        .await?;
        if owned.is_none() {
            tx.commit().await?;
            return Ok(false);
        }
        sqlx::query(
            "UPDATE advisor_reviews
             SET status = 'completed', verdict = ?, finished_at = ?, response_json = ?
             WHERE id = ? AND status = 'started'",
        )
        .bind(&completion.verdict)
        .bind(&completion.finished_at)
        .bind(&completion.response_json)
        .bind(completion.review_id)
        .execute(&mut *tx)
        .await?;
        for finding in &completion.findings {
            sqlx::query(
                "INSERT INTO advisor_findings
                    (run_id, finding_key, origin, basis, statement, requirement, evidence,
                     location, consequence, expected, causal_evidence, discovered_round,
                     discovered_attempt, status, created_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'open', ?)",
            )
            .bind(completion.run_id)
            .bind(&finding.finding_key)
            .bind(&finding.origin)
            .bind(&finding.basis)
            .bind(&finding.statement)
            .bind(&finding.requirement)
            .bind(&finding.evidence)
            .bind(&finding.location)
            .bind(&finding.consequence)
            .bind(&finding.expected)
            .bind(&finding.causal_evidence)
            .bind(finding.discovered_round as i64)
            .bind(finding.discovered_attempt as i64)
            .bind(&at)
            .execute(&mut *tx)
            .await?;
        }
        for decision in &completion.decisions {
            sqlx::query(
                "INSERT INTO advisor_decisions
                    (run_id, finding_key, round_number, decision, reason, created_at)
                 VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(completion.run_id)
            .bind(&decision.finding_key)
            .bind(decision.round_number as i64)
            .bind(&decision.decision)
            .bind(&decision.reason)
            .bind(&at)
            .execute(&mut *tx)
            .await?;
        }
        for key in &completion.resolved_finding_keys {
            sqlx::query(
                "UPDATE advisor_findings SET status = 'resolved'
                 WHERE run_id = ? AND finding_key = ?",
            )
            .bind(completion.run_id)
            .bind(key)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "UPDATE advisor_runs
             SET status = ?, exhaustion_cause = ?,
                 finished_at = COALESCE(?, finished_at)
             WHERE id = ?",
        )
        .bind(&completion.run_status)
        .bind(&completion.exhaustion_cause)
        .bind(&completion.run_finished_at)
        .bind(completion.run_id)
        .execute(&mut *tx)
        .await?;
        if completion.run_status == "APPROVED" {
            self.enqueue_advisory_approved(&mut tx, task_id).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Record a non-interruption Advisor invocation error.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_advisor_review_error(
        &self,
        expected_generation: i64,
        task_id: &str,
        run_id: i64,
        review_id: i64,
        finished_at: &str,
        error_kind: &str,
        error_detail: &str,
        response_json: Option<&str>,
    ) -> Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let owned: Option<i64> = sqlx::query_scalar(
            "SELECT claim_generation FROM tasks
             WHERE id = ? AND claim_generation = ?
               AND state IN ('running', 'validating')",
        )
        .bind(task_id)
        .bind(expected_generation)
        .fetch_optional(&mut *tx)
        .await?;
        if owned.is_none() {
            tx.commit().await?;
            return Ok(false);
        }
        sqlx::query(
            "UPDATE advisor_reviews
             SET status = 'error', finished_at = ?, error_kind = ?, error_detail = ?,
                 response_json = ?
             WHERE id = ? AND status = 'started'",
        )
        .bind(finished_at)
        .bind(error_kind)
        .bind(error_detail)
        .bind(response_json)
        .bind(review_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE advisor_runs SET status = 'ERROR', finished_at = ? WHERE id = ?",
        )
        .bind(finished_at)
        .bind(run_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Record an interrupted invocation separately without publishing any
    /// decision or consuming a completed review round.
    pub async fn record_advisor_review_interrupted(
        &self,
        review_id: i64,
        expected_generation: i64,
        detail: &str,
    ) -> Result<bool> {
        let at = now_iso();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let updated = sqlx::query(
            "UPDATE advisor_reviews
             SET status = 'interrupted', finished_at = ?, error_kind = 'interrupted',
                 error_detail = ?
             WHERE id = ? AND status = 'started'
               AND run_id IN (
                   SELECT r.id FROM advisor_runs r
                   JOIN tasks t ON t.id = r.task_id
                   WHERE t.claim_generation = ?
                     AND t.state IN ('paused', 'discarding', 'running', 'validating')
               )",
        )
        .bind(&at)
        .bind(detail)
        .bind(review_id)
        .bind(expected_generation)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(updated.rows_affected() > 0)
    }

    /// Mark any in-flight Advisor invocation as interrupted during worker
    /// restart reconciliation.
    pub async fn mark_interrupted_advisor_reviews(&self, task_id: &str) -> Result<()> {
        let at = now_iso();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "UPDATE advisor_reviews
             SET status = 'interrupted', finished_at = ?, error_kind = 'worker_interrupted',
                 error_detail = 'worker interrupted during advisory review'
             WHERE status = 'started'
               AND run_id IN (SELECT id FROM advisor_runs WHERE task_id = ?)",
        )
        .bind(&at)
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE advisor_runs SET status = 'INTERRUPTED', finished_at = ?
             WHERE task_id = ? AND status = 'IN_PROGRESS'",
        )
        .bind(&at)
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn advisor_completed_round_count(&self, run_id: i64) -> Result<u32> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM advisor_reviews WHERE run_id = ? AND status = 'completed'",
        )
        .bind(run_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(count.max(0) as u32)
    }

    pub async fn advisor_review_count(&self, run_id: i64) -> Result<u32> {
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM advisor_reviews WHERE run_id = ?")
                .bind(run_id)
                .fetch_one(&self.pool)
                .await?;
        Ok(count.max(0) as u32)
    }

    pub async fn advisor_findings(&self, run_id: i64) -> Result<Vec<AdvisorFinding>> {
        let rows = sqlx::query_as::<_, AdvisorFindingRow>(
            "SELECT id, run_id, finding_key, origin, basis, statement, requirement,
                    evidence, location, consequence, expected, causal_evidence,
                    discovered_round, discovered_attempt, status, created_at
             FROM advisor_findings WHERE run_id = ? ORDER BY id",
        )
        .bind(run_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(AdvisorFindingRow::into_record).collect())
    }

    pub async fn advisor_decisions(&self, run_id: i64) -> Result<Vec<AdvisorDecision>> {
        let rows = sqlx::query_as::<_, AdvisorDecisionRow>(
            "SELECT id, run_id, finding_key, round_number, decision, reason, created_at
             FROM advisor_decisions WHERE run_id = ? ORDER BY id",
        )
        .bind(run_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(AdvisorDecisionRow::into_record)
            .collect())
    }

    pub async fn advisor_reviews(&self, run_id: i64) -> Result<Vec<AdvisorReview>> {
        let rows = sqlx::query_as::<_, AdvisorReviewRow>(
            "SELECT id, run_id, round_number, mode, attempt_number, started_at, finished_at,
                    status, verdict, error_kind, error_detail, candidate_identity,
                    spec_identity, validation_json, context_json, response_json,
                    repair_context_json
             FROM advisor_reviews WHERE run_id = ? ORDER BY id",
        )
        .bind(run_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(AdvisorReviewRow::into_record).collect())
    }

    pub async fn advisor_latest_completed_review(
        &self,
        run_id: i64,
    ) -> Result<Option<AdvisorReview>> {
        let row = sqlx::query_as::<_, AdvisorReviewRow>(
            "SELECT id, run_id, round_number, mode, attempt_number, started_at, finished_at,
                    status, verdict, error_kind, error_detail, candidate_identity,
                    spec_identity, validation_json, context_json, response_json,
                    repair_context_json
             FROM advisor_reviews
             WHERE run_id = ? AND status = 'completed'
             ORDER BY round_number DESC, id DESC LIMIT 1",
        )
        .bind(run_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(AdvisorReviewRow::into_record))
    }

    /// All Advisor runs of a task, oldest first.
    pub async fn advisor_runs(&self, task_id: &str) -> Result<Vec<AdvisorRun>> {
        let rows = sqlx::query_as::<_, AdvisorRunRow>(
            "SELECT id, run_uid, task_id, run_number, status, reviewer_alias, policy_json,
                    max_rounds, strict, exhaustion_cause, spec_identity, started_at, finished_at
             FROM advisor_runs WHERE task_id = ? ORDER BY run_number",
        )
        .bind(task_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(AdvisorRunRow::into_record).collect())
    }

    /// Persist the per-finding repair instructions recorded before one repair
    /// attempt. Idempotent per run/round/finding/attempt.
    pub async fn record_advisor_repair(
        &self,
        run_id: i64,
        round_number: u32,
        finding_key: &str,
        attempt_number: u32,
        instructions: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT OR IGNORE INTO advisor_repairs
                (run_id, round_number, finding_key, attempt_number, instructions, created_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(run_id)
        .bind(round_number as i64)
        .bind(finding_key)
        .bind(attempt_number as i64)
        .bind(instructions)
        .bind(now_iso())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn advisor_repairs(&self, run_id: i64) -> Result<Vec<AdvisorRepair>> {
        let rows = sqlx::query_as::<_, AdvisorRepairRow>(
            "SELECT id, run_id, round_number, finding_key, attempt_number, instructions,
                    created_at, finished_at, attempt_outcome, validation_verdict, error_detail
             FROM advisor_repairs WHERE run_id = ? ORDER BY id",
        )
        .bind(run_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(AdvisorRepairRow::into_record).collect())
    }

    /// Display summaries for every Advisor run of a task, oldest first.
    /// Tasks without review records return an empty vector (no invented
    /// reviews for historical tasks).
    pub async fn advisor_summaries(&self, task_id: &str) -> Result<Vec<AdvisorSummary>> {
        let runs = self.advisor_runs(task_id).await?;
        let mut out = Vec::new();
        for run in runs {
            let reviews = self.advisor_reviews(run.id).await?;
            let findings = self.advisor_findings(run.id).await?;
            let decisions = self.advisor_decisions(run.id).await?;
            out.push(build_advisor_summary(run, &reviews, &findings, &decisions));
        }
        Ok(out)
    }

    pub async fn advisor_summary(&self, task_id: &str) -> Result<Option<AdvisorSummary>> {
        Ok(self.advisor_summaries(task_id).await?.pop())
    }

    // ----- structured task logs -----

    /// Highest persisted log sequence number for a task (0 when empty).
    pub async fn max_log_seq(&self, task_id: &str) -> Result<i64> {
        let max: Option<i64> = sqlx::query_scalar(
            "SELECT MAX(seq) FROM task_log_events WHERE task_id = ?",
        )
        .bind(task_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(max.unwrap_or(0))
    }

    /// Persist a batch of already-sequenced log events idempotently.
    ///
    /// Retrying an accepted batch does not duplicate events because the
    /// primary key `(task_id, seq)` conflicts are ignored. The whole batch
    /// commits atomically.
    pub async fn append_log_events(&self, events: &[LogEvent]) -> Result<()> {
        self.append_log_events_inner(events, false, None).await
    }

    /// Persist a batch only while the owning task still exists. Used by the
    /// live reporter so a concurrent discard cannot leave orphan events.
    pub async fn append_log_events_for_existing_task(&self, events: &[LogEvent]) -> Result<()> {
        self.append_log_events_inner(events, true, None).await
    }

    /// Persist a batch only while the claiming execution still owns the
    /// task; stale pipelines cannot append evidence to a newer execution.
    pub async fn append_log_events_for_execution(
        &self,
        events: &[LogEvent],
        claim_generation: i64,
    ) -> Result<()> {
        self.append_log_events_inner(events, true, Some(claim_generation))
            .await
    }

    async fn append_log_events_inner(
        &self,
        events: &[LogEvent],
        require_task: bool,
        execution_generation: Option<i64>,
    ) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        for event in events {
            let payload = serde_json::to_string(&event.payload).map_err(|e| {
                FactoryError::user(format!("cannot serialize log event payload: {e}"))
            })?;
            if let Some(claim_generation) = execution_generation {
                sqlx::query(
                    "INSERT OR IGNORE INTO task_log_events
                        (task_id, seq, attempt, timestamp, kind, stream, payload,
                         role, run_number, round_number)
                     SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ?
                     WHERE EXISTS (
                         SELECT 1 FROM tasks
                         WHERE id = ? AND claim_generation = ?
                           AND state IN ('running', 'validating', 'terminal')
                     )",
                )
                .bind(&event.task_id)
                .bind(event.seq)
                .bind(event.attempt.map(|a| a as i64))
                .bind(&event.timestamp)
                .bind(event.kind.as_str())
                .bind(&event.stream)
                .bind(&payload)
                .bind(event.role.map(|r| r.as_str()))
                .bind(event.run.map(|r| r as i64))
                .bind(event.round.map(|r| r as i64))
                .bind(&event.task_id)
                .bind(claim_generation)
                .execute(&mut *tx)
                .await?;
            } else if require_task {
                sqlx::query(
                    "INSERT OR IGNORE INTO task_log_events
                        (task_id, seq, attempt, timestamp, kind, stream, payload,
                         role, run_number, round_number)
                     SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ?
                     WHERE EXISTS (SELECT 1 FROM tasks WHERE id = ?)",
                )
                .bind(&event.task_id)
                .bind(event.seq)
                .bind(event.attempt.map(|a| a as i64))
                .bind(&event.timestamp)
                .bind(event.kind.as_str())
                .bind(&event.stream)
                .bind(&payload)
                .bind(event.role.map(|r| r.as_str()))
                .bind(event.run.map(|r| r as i64))
                .bind(event.round.map(|r| r as i64))
                .bind(&event.task_id)
                .execute(&mut *tx)
                .await?;
            } else {
                sqlx::query(
                    "INSERT OR IGNORE INTO task_log_events
                        (task_id, seq, attempt, timestamp, kind, stream, payload,
                         role, run_number, round_number)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&event.task_id)
                .bind(event.seq)
                .bind(event.attempt.map(|a| a as i64))
                .bind(&event.timestamp)
                .bind(event.kind.as_str())
                .bind(&event.stream)
                .bind(&payload)
                .bind(event.role.map(|r| r.as_str()))
                .bind(event.run.map(|r| r as i64))
                .bind(event.round.map(|r| r as i64))
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    /// Query persisted log events with sequence-based incremental retrieval,
    /// attempt/category filtering, tail selection and bounded pagination.
    pub async fn query_task_logs(
        &self,
        task_id: &str,
        query: &LogQuery,
    ) -> Result<Vec<LogEvent>> {
        if matches!(&query.kinds, Some(kinds) if kinds.is_empty()) {
            return Ok(Vec::new());
        }
        if matches!(query.tail, Some(0)) || matches!(query.limit, Some(0)) {
            return Ok(Vec::new());
        }
        let mut qb = QueryBuilder::new(
            "SELECT task_id, seq, attempt, timestamp, kind, stream, payload,
                    role, run_number, round_number
             FROM task_log_events WHERE task_id = ",
        );
        qb.push_bind(task_id);
        qb.push(" AND seq > ");
        qb.push_bind(query.after_seq);
        if let Some(attempt) = query.attempt {
            qb.push(" AND attempt = ");
            qb.push_bind(attempt as i64);
        }
        if let Some(role) = query.role {
            qb.push(" AND role = ");
            qb.push_bind(role.as_str());
        }
        if let Some(round) = query.round {
            qb.push(" AND round_number = ");
            qb.push_bind(round as i64);
        }
        if let Some(kinds) = &query.kinds {
            qb.push(" AND kind IN (");
            let mut separated = qb.separated(", ");
            for kind in kinds {
                separated.push_bind(kind.as_str());
            }
            separated.push_unseparated(")");
        }
        let tail_mode = query.tail.is_some();
        if let Some(tail) = query.tail {
            qb.push(" ORDER BY seq DESC LIMIT ");
            qb.push_bind(tail as i64);
        } else {
            qb.push(" ORDER BY seq ASC");
            if let Some(limit) = query.limit {
                qb.push(" LIMIT ");
                qb.push_bind(limit as i64);
            }
        }
        let rows: Vec<LogEventRow> = qb
            .build_query_as::<LogEventRow>()
            .fetch_all(&self.pool)
            .await?;
        let mut events = Vec::with_capacity(rows.len());
        for row in rows {
            events.push(row.into_event()?);
        }
        if tail_mode {
            events.reverse();
        }
        Ok(events)
    }

    /// Migrate legacy per-task text log files into SQLite as unstructured
    /// generic output events. Idempotent, transactional per task and
    /// non-destructive: original files are never modified or removed.
    ///
    /// Returns the number of legacy log files newly migrated.
    pub async fn migrate_legacy_logs(&self, dir: &Path) -> Result<usize> {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => {
                tracing::warn!("cannot scan legacy task log directory {}: {e}", dir.display());
                return Ok(0);
            }
        };
        let mut legacy_secrets: Option<Vec<String>> = None;
        let mut migrated = 0usize;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    tracing::warn!("cannot read legacy task log entry: {e}");
                    continue;
                }
            };
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("log") {
                continue;
            }
            let Some(task_id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let task_id = task_id.to_string();
            let exists: Option<i64> = match sqlx::query_scalar("SELECT 1 FROM tasks WHERE id = ?")
                .bind(&task_id)
                .fetch_optional(&self.pool)
                .await
            {
                Ok(row) => row,
                Err(e) => {
                    tracing::warn!("legacy log migration skipped for {task_id}: {e}");
                    continue;
                }
            };
            if exists.is_none() {
                continue;
            }
            let already: Option<i64> = match sqlx::query_scalar(
                "SELECT 1 FROM legacy_log_migrations WHERE task_id = ?",
            )
            .bind(&task_id)
            .fetch_optional(&self.pool)
            .await
            {
                Ok(row) => row,
                Err(e) => {
                    tracing::warn!("legacy log migration skipped for {task_id}: {e}");
                    continue;
                }
            };
            if already.is_some() {
                continue;
            }
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(e) => {
                    tracing::warn!(
                        "cannot read legacy log file {}: {e}; original preserved",
                        path.display()
                    );
                    continue;
                }
            };
            if bytes.is_empty() {
                let _ = sqlx::query(
                    "INSERT OR IGNORE INTO legacy_log_migrations
                        (task_id, migrated_at, bytes, event_seq)
                     VALUES (?, ?, 0, 0)",
                )
                .bind(&task_id)
                .bind(now_iso())
                .execute(&self.pool)
                .await;
                continue;
            }
            let raw = String::from_utf8_lossy(&bytes);
            let secrets = legacy_secrets
                .get_or_insert_with(|| self.resolve_redaction_secrets())
                .as_slice();
            let text = crate::task_log::redact_text(
                secrets.iter().map(String::as_str),
                &raw,
            );
            let payload = serde_json::json!({ "text": text, "legacy": true });
            let payload = match serde_json::to_string(&payload) {
                Ok(payload) => payload,
                Err(e) => {
                    tracing::warn!("cannot serialize migrated log for {task_id}: {e}");
                    continue;
                }
            };
            let result: Result<bool> = async {
                let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
                let claimed = sqlx::query(
                    "INSERT OR IGNORE INTO legacy_log_migrations
                        (task_id, migrated_at, bytes, event_seq)
                     VALUES (?, ?, ?, 0)",
                )
                .bind(&task_id)
                .bind(now_iso())
                .bind(bytes.len() as i64)
                .execute(&mut *tx)
                .await?;
                if claimed.rows_affected() == 0 {
                    tx.rollback().await?;
                    return Ok(false);
                }
                let seq: i64 = sqlx::query_scalar(
                    "SELECT COALESCE(MAX(seq), 0) + 1 FROM task_log_events WHERE task_id = ?",
                )
                .bind(&task_id)
                .fetch_one(&mut *tx)
                .await?;
                sqlx::query(
                    "INSERT INTO task_log_events
                        (task_id, seq, attempt, timestamp, kind, stream, payload)
                     VALUES (?, ?, NULL, NULL, ?, 'legacy', ?)",
                )
                .bind(&task_id)
                .bind(seq)
                .bind(LogKind::GenericOutput.as_str())
                .bind(&payload)
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    "UPDATE legacy_log_migrations SET event_seq = ? WHERE task_id = ?",
                )
                .bind(seq)
                .bind(&task_id)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                Ok(true)
            }
            .await;
            match result {
                Ok(true) => {
                    migrated += 1;
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(
                        "legacy log migration failed for {task_id}: {e}; original preserved"
                    );
                }
            }
        }
        Ok(migrated)
    }

    /// Best-effort resolution of machine secrets for redacting legacy text
    /// before migration. Uses the configured backend (native or env); missing
    /// credentials or credential storage never block migration.
    fn resolve_redaction_secrets(&self) -> Vec<String> {
        let config = match self.machine_config_path.as_deref() {
            Some(path) => crate::secrets::MachineConfig::load_runtime_from(path),
            None => crate::secrets::MachineConfig::load_runtime(),
        };
        let Ok(config) = config else {
            return Vec::new();
        };
        if config.secrets.inject.is_empty() {
            return Vec::new();
        }
        let native = crate::secrets::NativeCredentialStore;
        let credentials: &dyn crate::secrets::CredentialStore = match &self.credentials {
            Some(store) => store.as_ref(),
            None => &native,
        };
        let resolved = match &self.env_provider {
            Some(provider) => crate::secrets::resolve_available_secrets_for_config(
                &config.secrets,
                &config.secrets.inject,
                credentials,
                provider.as_ref(),
            ),
            None => crate::secrets::resolve_available_secrets_for_config(
                &config.secrets,
                &config.secrets.inject,
                credentials,
                &crate::secrets::system_env,
            ),
        };
        resolved
            .into_iter()
            .map(|(_, value)| value)
            .collect()
    }

    /// Secret values redacted from outbox notification content: configured
    /// injected secrets plus the Telegram bot token when notifications are
    /// enabled. Missing credentials never fail enqueueing.
    fn resolve_notification_redaction_secrets(&self) -> Vec<String> {
        let mut secrets = self.resolve_redaction_secrets();
        let Ok(config) = self.load_machine_config() else {
            return secrets;
        };
        if !config.notifications.telegram.enabled {
            return secrets;
        }
        let native = crate::secrets::NativeCredentialStore;
        let credentials: &dyn crate::secrets::CredentialStore = match &self.credentials {
            Some(store) => store.as_ref(),
            None => &native,
        };
        let token = match &self.env_provider {
            Some(provider) => {
                crate::notifications::resolve_telegram_token(&config, credentials, provider.as_ref())
            }
            None => crate::notifications::resolve_telegram_token(
                &config,
                credentials,
                &crate::secrets::system_env,
            ),
        };
        if let Ok(token) = token {
            if !token.is_empty() && !secrets.iter().any(|existing| existing == &token) {
                secrets.push(token);
            }
        }
        secrets
    }

    // ----- notification outbox -----

    /// Insert one pending notification into the outbox within `tx`, when
    /// machine-wide Telegram notifications are enabled for this event.
    ///
    /// The caller owns the transaction, so the task state update and the
    /// outbox row commit or roll back together (transactional outbox).
    async fn enqueue_notification(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        task_id: &str,
        event: &str,
    ) -> Result<()> {
        let Some(telegram) = load_telegram_config(self.machine_config_path.as_deref()) else {
            return Ok(());
        };
        if !telegram.enabled || !telegram.event_enabled(event) {
            return Ok(());
        }
        let Some(row) = notification_task_row_tx(tx, task_id).await? else {
            return Ok(());
        };
        let duration_secs = notification_duration_secs(&row, event);
        let details = notification_details(event, &row, duration_secs);
        let secrets = self.resolve_notification_redaction_secrets();
        let message =
            redact_notification_text(&secrets, &crate::notifications::format_message(&details));
        let meta = NotificationMeta {
            run_id: None,
            run_number: None,
            round_number: None,
            dedupe_key: None,
        };
        insert_outbox_row(
            tx,
            task_id,
            Some(&row.project_id),
            event,
            &message,
            &meta,
        )
        .await
    }

    /// Enqueue a terminal task notification enriched with Advisor outcome
    /// detail for reviewed tasks. When a matching advisory outcome event
    /// (`advisory_exhausted` or `advisory_failed`) is also selected, the
    /// combined terminal message is enqueued once; when only the advisory
    /// outcome event is selected, one advisory notification is enqueued.
    async fn enqueue_terminal_notification(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        task_id: &str,
        event: &str,
        generation: i64,
    ) -> Result<()> {
        let Some(telegram) = load_telegram_config(self.machine_config_path.as_deref()) else {
            return Ok(());
        };
        if !telegram.enabled {
            return Ok(());
        }
        let advisor = advisor_notification_data_tx(tx, task_id).await?;
        let status = advisor
            .as_ref()
            .map(|data| data.run.status.as_str())
            .unwrap_or("");
        let reviewed = matches!(status, "APPROVED" | "EXHAUSTED" | "ERROR");
        let advisory_event = if reviewed {
            match status {
                "EXHAUSTED" => Some("advisory_exhausted"),
                "ERROR" => Some("advisory_failed"),
                _ => None,
            }
        } else {
            None
        };
        let terminal_enabled = telegram.event_enabled(event);
        let advisory_enabled = advisory_event
            .map(|candidate| telegram.event_enabled(candidate))
            .unwrap_or(false);
        if !terminal_enabled && !advisory_enabled {
            return Ok(());
        }
        let chosen_event = if terminal_enabled {
            event
        } else {
            advisory_event.unwrap_or(event)
        };
        let Some(row) = notification_task_row_tx(tx, task_id).await? else {
            return Ok(());
        };
        let duration_secs = notification_duration_secs(&row, event);
        let secrets = self.resolve_notification_redaction_secrets();
        let message = match advisor.as_ref().filter(|_| reviewed) {
            Some(data) => build_advisor_notice_message(
                &row,
                chosen_event,
                "outcome",
                data,
                &secrets,
                data.latest_round,
                Some(data.summary.max_rounds),
                None,
                None,
                Some(event),
                duration_secs,
            ),
            None => {
                let details = notification_details(event, &row, duration_secs);
                crate::notifications::format_message(&details)
            }
        };
        let message = redact_notification_text(&secrets, &message);
        let dedupe = if terminal_enabled {
            format!("result:{task_id}:{generation}:{event}")
        } else if let Some(data) = advisor.as_ref() {
            format!("{chosen_event}:{}", data.run.run_uid)
        } else {
            format!("result:{task_id}:{generation}:{event}")
        };
        let meta = NotificationMeta {
            run_id: advisor.as_ref().map(|data| data.run.id),
            run_number: advisor.as_ref().map(|data| data.run.run_number),
            round_number: advisor.as_ref().and_then(|data| data.latest_round),
            dedupe_key: Some(dedupe.as_str()),
        };
        insert_outbox_row(
            tx,
            task_id,
            Some(&row.project_id),
            chosen_event,
            &message,
            &meta,
        )
        .await
    }

    /// Opt-in notification for one started Advisor review round.
    async fn enqueue_advisory_started(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        task_id: &str,
        round_number: u32,
        attempt_number: u32,
    ) -> Result<()> {
        let Some(telegram) = load_telegram_config(self.machine_config_path.as_deref()) else {
            return Ok(());
        };
        if !telegram.enabled || !telegram.event_enabled("advisory_started") {
            return Ok(());
        }
        let Some(data) = advisor_notification_data_tx(tx, task_id).await? else {
            return Ok(());
        };
        let Some(row) = notification_task_row_tx(tx, task_id).await? else {
            return Ok(());
        };
        let secrets = self.resolve_notification_redaction_secrets();
        let allowed = data.summary.max_rounds;
        let message = build_advisor_notice_message(
            &row,
            "advisory_started",
            "started",
            &data,
            &secrets,
            Some(round_number),
            Some(allowed),
            Some(allowed.saturating_sub(round_number)),
            row.max_attempts
                .map(|max| (max.max(0) as u32).saturating_sub(attempt_number)),
            None,
            None,
        );
        let message = redact_notification_text(&secrets, &message);
        let dedupe = format!("advisory_started:{}:{round_number}", data.run.run_uid);
        let meta = NotificationMeta {
            run_id: Some(data.run.id),
            run_number: Some(data.run.run_number),
            round_number: Some(round_number),
            dedupe_key: Some(dedupe.as_str()),
        };
        insert_outbox_row(
            tx,
            task_id,
            Some(&row.project_id),
            "advisory_started",
            &message,
            &meta,
        )
        .await
    }

    /// Opt-in notification that a committed repair transition follows Advisor
    /// blockers. Called inside the repair transaction so a rejected or stale
    /// transition never announces a repair.
    async fn enqueue_advisory_changes_requested(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        task_id: &str,
    ) -> Result<()> {
        let Some(telegram) = load_telegram_config(self.machine_config_path.as_deref()) else {
            return Ok(());
        };
        if !telegram.enabled || !telegram.event_enabled("advisory_changes_requested") {
            return Ok(());
        }
        let Some(data) = advisor_notification_data_tx(tx, task_id).await? else {
            return Ok(());
        };
        if data.run.status != "IN_PROGRESS" || data.summary.finding_counts.open == 0 {
            return Ok(());
        }
        let Some(round) = data.latest_round else {
            return Ok(());
        };
        let Some(row) = notification_task_row_tx(tx, task_id).await? else {
            return Ok(());
        };
        let secrets = self.resolve_notification_redaction_secrets();
        let allowed = data.summary.max_rounds;
        let message = build_advisor_notice_message(
            &row,
            "advisory_changes_requested",
            "changes_requested",
            &data,
            &secrets,
            Some(round),
            Some(allowed),
            Some(allowed.saturating_sub(round)),
            row.max_attempts
                .map(|max| {
                    (max.max(0) as u32).saturating_sub(row.attempts_used.max(0) as u32)
                }),
            None,
            None,
        );
        let message = redact_notification_text(&secrets, &message);
        let dedupe = format!(
            "advisory_changes_requested:{}:{round}",
            data.run.run_uid
        );
        let meta = NotificationMeta {
            run_id: Some(data.run.id),
            run_number: Some(data.run.run_number),
            round_number: Some(round),
            dedupe_key: Some(dedupe.as_str()),
        };
        insert_outbox_row(
            tx,
            task_id,
            Some(&row.project_id),
            "advisory_changes_requested",
            &message,
            &meta,
        )
        .await
    }

    /// Opt-in notification for an approved Advisor review. Approval alone
    /// never claims a commit; finalization reports the actual task outcome.
    async fn enqueue_advisory_approved(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        task_id: &str,
    ) -> Result<()> {
        let Some(telegram) = load_telegram_config(self.machine_config_path.as_deref()) else {
            return Ok(());
        };
        if !telegram.enabled || !telegram.event_enabled("advisory_approved") {
            return Ok(());
        }
        let Some(data) = advisor_notification_data_tx(tx, task_id).await? else {
            return Ok(());
        };
        if data.run.status != "APPROVED" {
            return Ok(());
        }
        let Some(row) = notification_task_row_tx(tx, task_id).await? else {
            return Ok(());
        };
        let secrets = self.resolve_notification_redaction_secrets();
        let round = data.latest_round.unwrap_or(data.summary.used_rounds);
        let message = build_advisor_notice_message(
            &row,
            "advisory_approved",
            "approved",
            &data,
            &secrets,
            Some(round),
            Some(data.summary.max_rounds),
            Some(0),
            None,
            None,
            None,
        );
        let message = redact_notification_text(&secrets, &message);
        let dedupe = format!("advisory_approved:{}:{round}", data.run.run_uid);
        let meta = NotificationMeta {
            run_id: Some(data.run.id),
            run_number: Some(data.run.run_number),
            round_number: Some(round),
            dedupe_key: Some(dedupe.as_str()),
        };
        insert_outbox_row(
            tx,
            task_id,
            Some(&row.project_id),
            "advisory_approved",
            &message,
            &meta,
        )
        .await
    }

    /// Pending notifications whose retry time has arrived.
    pub async fn due_notifications(&self, now: &str, limit: i64) -> Result<Vec<NotificationRecord>> {
        let rows = sqlx::query_as::<_, NotificationRow>(
            "SELECT id, task_id, project_id, event, message, status, attempts,
                    next_attempt_at, last_error, created_at, delivered_at,
                    run_id, run_number, round_number
             FROM notifications
             WHERE status = 'pending' AND (next_attempt_at IS NULL OR next_attempt_at <= ?)
             ORDER BY id LIMIT ?",
        )
        .bind(now)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(NotificationRow::into_record).collect())
    }

    /// List every outbox entry ordered by creation.
    pub async fn list_notifications(&self) -> Result<Vec<NotificationRecord>> {
        let rows = sqlx::query_as::<_, NotificationRow>(
            "SELECT id, task_id, project_id, event, message, status, attempts,
                    next_attempt_at, last_error, created_at, delivered_at,
                    run_id, run_number, round_number
             FROM notifications ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(NotificationRow::into_record).collect())
    }

    /// Enqueue one lifecycle alert notification directly (used for
    /// pause/resume/retry failure alerts). Honors the Telegram enabled
    /// flag; delivery failures never propagate to the caller.
    pub async fn enqueue_alert(&self, task_id: &str, event: &str, message: &str) -> Result<()> {
        let loaded = match self.machine_config_path.as_deref() {
            Some(path) => crate::secrets::MachineConfig::load_runtime_from(path),
            None => crate::secrets::MachineConfig::load_runtime(),
        };
        let config = loaded.unwrap_or_default();
        if !config.notifications.telegram.enabled {
            return Ok(());
        }
        let now = now_iso_millis();
        sqlx::query(
            "INSERT INTO notifications
                (task_id, project_id, event, message, status, attempts, next_attempt_at, created_at)
             SELECT ?, t.project_id, ?, ?, 'pending', 0, ?, ? FROM tasks t WHERE t.id = ?",
        )
        .bind(task_id)
        .bind(event)
        .bind(message)
        .bind(&now)
        .bind(&now)
        .bind(task_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Mark a notification delivered after a successful Telegram request.
    pub async fn complete_notification(&self, id: i64, attempts: i64) -> Result<()> {
        let at = now_iso_millis();
        sqlx::query(
            "UPDATE notifications
             SET status = 'delivered', attempts = ?, last_attempt_at = ?,
                 delivered_at = ?, next_attempt_at = NULL, last_error = NULL
             WHERE id = ?",
        )
        .bind(attempts)
        .bind(&at)
        .bind(&at)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Record a failed delivery attempt. `next_attempt_at = None` marks the
    /// notification permanently failed after the attempt limit.
    pub async fn fail_notification(
        &self,
        id: i64,
        attempts: i64,
        next_attempt_at: Option<&str>,
        error: &str,
    ) -> Result<()> {
        let at = now_iso_millis();
        let status = if next_attempt_at.is_some() {
            "pending"
        } else {
            "failed"
        };
        sqlx::query(
            "UPDATE notifications
             SET status = ?, attempts = ?, last_attempt_at = ?,
                 next_attempt_at = ?, last_error = ?
             WHERE id = ?",
        )
        .bind(status)
        .bind(attempts)
        .bind(&at)
        .bind(next_attempt_at)
        .bind(error)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

fn notification_event_for(to: TaskState, outcome: Option<&str>) -> Option<&'static str> {
    match to {
        TaskState::Queued | TaskState::Blocked | TaskState::Terminal | TaskState::Discarding => {
            None
        }
        TaskState::Running => Some("running"),
        TaskState::Validating => Some("validating"),
        TaskState::Completed => Some("completed"),
        TaskState::Failed => {
            if outcome == Some("interrupted") {
                Some("interrupted")
            } else {
                Some("failed")
            }
        }
        TaskState::Withdrawn => Some("withdrawn"),
        TaskState::Paused => Some("paused"),
    }
}

struct AdvisorNotificationData {
    run: AdvisorRun,
    summary: AdvisorSummary,
    error_kind: Option<String>,
    latest_round: Option<u32>,
}

struct NotificationMeta<'a> {
    run_id: Option<i64>,
    run_number: Option<u32>,
    round_number: Option<u32>,
    dedupe_key: Option<&'a str>,
}

fn load_telegram_config(config_path: Option<&Path>) -> Option<crate::secrets::TelegramConfig> {
    let loaded = match config_path {
        Some(path) => crate::secrets::MachineConfig::load_runtime_from(path),
        None => crate::secrets::MachineConfig::load_runtime(),
    };
    match loaded {
        Ok(config) => Some(config.notifications.telegram),
        Err(e) => {
            tracing::warn!("cannot load notification configuration: {e}");
            None
        }
    }
}

async fn notification_task_row_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    task_id: &str,
) -> Result<Option<NotificationTaskRow>> {
    let row = sqlx::query_as::<_, NotificationTaskRow>(
        "SELECT t.id, t.project_id, t.title, COALESCE(p.name, t.project_id) AS project_name,
                t.started_at, t.finished_at, t.failure_stage, t.failure_detail,
                t.branch, t.commit_ref, t.outcome, t.max_attempts, t.attempts_used
         FROM tasks t
         LEFT JOIN projects p ON p.id = t.project_id
         WHERE t.id = ?",
    )
    .bind(task_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row)
}

async fn advisor_notification_data_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    task_id: &str,
) -> Result<Option<AdvisorNotificationData>> {
    let retries: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM task_events WHERE task_id = ? AND kind = 'manual_retry'",
    )
    .bind(task_id)
    .fetch_one(&mut **tx)
    .await?;
    let run_number = retries.max(0) as u32 + 1;
    let run_row = sqlx::query_as::<_, AdvisorRunRow>(
        "SELECT id, run_uid, task_id, run_number, status, reviewer_alias, policy_json,
                max_rounds, strict, exhaustion_cause, spec_identity, started_at, finished_at
         FROM advisor_runs WHERE task_id = ? AND run_number = ?",
    )
    .bind(task_id)
    .bind(run_number as i64)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(run_row) = run_row else {
        return Ok(None);
    };
    let run = run_row.into_record();
    let review_rows = sqlx::query_as::<_, AdvisorReviewRow>(
        "SELECT id, run_id, round_number, mode, attempt_number, started_at, finished_at,
                status, verdict, error_kind, error_detail, candidate_identity,
                spec_identity, validation_json, context_json, response_json,
                repair_context_json
         FROM advisor_reviews WHERE run_id = ? ORDER BY id",
    )
    .bind(run.id)
    .fetch_all(&mut **tx)
    .await?;
    let reviews: Vec<AdvisorReview> = review_rows
        .into_iter()
        .map(AdvisorReviewRow::into_record)
        .collect();
    let finding_rows = sqlx::query_as::<_, AdvisorFindingRow>(
        "SELECT id, run_id, finding_key, origin, basis, statement, requirement,
                evidence, location, consequence, expected, causal_evidence,
                discovered_round, discovered_attempt, status, created_at
         FROM advisor_findings WHERE run_id = ? ORDER BY id",
    )
    .bind(run.id)
    .fetch_all(&mut **tx)
    .await?;
    let findings: Vec<AdvisorFinding> = finding_rows
        .into_iter()
        .map(AdvisorFindingRow::into_record)
        .collect();
    let decision_rows = sqlx::query_as::<_, AdvisorDecisionRow>(
        "SELECT id, run_id, finding_key, round_number, decision, reason, created_at
         FROM advisor_decisions WHERE run_id = ? ORDER BY id",
    )
    .bind(run.id)
    .fetch_all(&mut **tx)
    .await?;
    let decisions: Vec<AdvisorDecision> = decision_rows
        .into_iter()
        .map(AdvisorDecisionRow::into_record)
        .collect();
    let latest_round = reviews.iter().map(|review| review.round_number).max();
    let error_kind = reviews
        .iter()
        .rev()
        .find(|review| review.status == "error")
        .and_then(|review| review.error_kind.clone());
    let summary = build_advisor_summary(run.clone(), &reviews, &findings, &decisions);
    Ok(Some(AdvisorNotificationData {
        run,
        summary,
        error_kind,
        latest_round,
    }))
}

fn notification_duration_secs(row: &NotificationTaskRow, event: &str) -> Option<i64> {
    match (&row.started_at, &row.finished_at) {
        (Some(start), Some(end)) => Some((parse_ts(end) - parse_ts(start)).num_seconds()),
        (Some(start), None) if event != "running" => {
            Some((Utc::now() - parse_ts(start)).num_seconds())
        }
        _ => None,
    }
}

fn notification_details<'a>(
    event: &'a str,
    row: &'a NotificationTaskRow,
    duration_secs: Option<i64>,
) -> crate::notifications::NotificationDetails<'a> {
    crate::notifications::NotificationDetails {
        event,
        project: &row.project_name,
        task_id: &row.id,
        title: &row.title,
        branch: row.branch.as_deref(),
        duration_secs,
        commit: row.commit_ref.as_deref(),
        failure_stage: row.failure_stage.as_deref(),
        failure_reason: row.failure_detail.as_deref(),
    }
}

fn redact_notification_text(secrets: &[String], text: &str) -> String {
    crate::task_log::redact_text(secrets.iter().map(String::as_str), text)
}

fn redacted_unresolved(secrets: &[String], summary: &AdvisorSummary) -> Vec<AdvisorUnresolved> {
    summary
        .unresolved
        .iter()
        .map(|item| AdvisorUnresolved {
            id: item.id.clone(),
            statement: redact_notification_text(secrets, &item.statement),
            requirement: redact_notification_text(secrets, &item.requirement),
            location: item
                .location
                .as_deref()
                .map(|location| redact_notification_text(secrets, location)),
            reason: redact_notification_text(secrets, &item.reason),
            discovered_round: item.discovered_round,
            open_rounds: item.open_rounds,
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn build_advisor_notice_message(
    row: &NotificationTaskRow,
    chosen_event: &str,
    kind: &str,
    data: &AdvisorNotificationData,
    secrets: &[String],
    round: Option<u32>,
    max_rounds: Option<u32>,
    rounds_remaining: Option<u32>,
    attempts_remaining: Option<u32>,
    task_event: Option<&str>,
    duration_secs: Option<i64>,
) -> String {
    let summary = &data.summary;
    let unresolved = redacted_unresolved(secrets, summary);
    let reviewer = summary
        .reviewer
        .as_deref()
        .map(|value| redact_notification_text(secrets, value));
    let exhaustion = summary
        .exhaustion_cause
        .as_deref()
        .map(|value| redact_notification_text(secrets, value));
    let error_kind = data
        .error_kind
        .as_deref()
        .map(|value| redact_notification_text(secrets, value));
    let error_detail = summary
        .error_detail
        .as_deref()
        .map(|value| redact_notification_text(secrets, value));
    let details = notification_details(chosen_event, row, duration_secs);
    let advisor = crate::notifications::AdvisorNotification {
        kind,
        status: &summary.status,
        reviewer: reviewer.as_deref(),
        used_rounds: summary.used_rounds,
        allowed_rounds: summary.allowed_rounds,
        resolved: summary.finding_counts.resolved,
        remaining: summary.finding_counts.open,
        total: summary.finding_counts.total,
        exhaustion_cause: exhaustion.as_deref(),
        error_kind: error_kind.as_deref(),
        error_detail: error_detail.as_deref(),
        task_outcome: row.outcome.as_deref(),
        task_event,
        task_commit: row.commit_ref.as_deref(),
        round,
        max_rounds,
        rounds_remaining,
        attempts_remaining,
        findings: &unresolved,
    };
    crate::notifications::format_advisor_message(&details, &advisor)
}

async fn insert_outbox_row(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    task_id: &str,
    project_id: Option<&str>,
    event: &str,
    message: &str,
    meta: &NotificationMeta<'_>,
) -> Result<()> {
    let now = now_iso_millis();
    sqlx::query(
        "INSERT OR IGNORE INTO notifications
            (task_id, project_id, event, message, status, attempts, next_attempt_at,
             created_at, run_id, run_number, round_number, dedupe_key)
         VALUES (?, ?, ?, ?, 'pending', 0, ?, ?, ?, ?, ?, ?)",
    )
    .bind(task_id)
    .bind(project_id)
    .bind(event)
    .bind(message)
    .bind(&now)
    .bind(&now)
    .bind(meta.run_id)
    .bind(meta.run_number.map(i64::from))
    .bind(meta.round_number.map(i64::from))
    .bind(meta.dedupe_key)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct NotificationTaskRow {
    id: String,
    project_id: String,
    title: String,
    project_name: String,
    started_at: Option<String>,
    finished_at: Option<String>,
    failure_stage: Option<String>,
    failure_detail: Option<String>,
    branch: Option<String>,
    commit_ref: Option<String>,
    outcome: Option<String>,
    max_attempts: Option<i64>,
    attempts_used: i64,
}

#[derive(sqlx::FromRow)]
struct NotificationRow {
    id: i64,
    task_id: String,
    project_id: Option<String>,
    event: String,
    message: String,
    status: String,
    attempts: i64,
    next_attempt_at: Option<String>,
    last_error: Option<String>,
    created_at: String,
    delivered_at: Option<String>,
    run_id: Option<i64>,
    run_number: Option<i64>,
    round_number: Option<i64>,
}

impl NotificationRow {
    fn into_record(self) -> NotificationRecord {
        NotificationRecord {
            id: self.id,
            task_id: self.task_id,
            project_id: self.project_id,
            event: self.event,
            message: self.message,
            status: self.status,
            attempts: self.attempts,
            next_attempt_at: self.next_attempt_at,
            last_error: self.last_error,
            created_at: self.created_at,
            delivered_at: self.delivered_at,
            run_id: self.run_id,
            run_number: self.run_number.map(|value| value.max(0) as u32),
            round_number: self.round_number.map(|value| value.max(0) as u32),
        }
    }
}

/// Final evidence attached to a task result.
#[derive(Debug, Clone, Default)]
pub struct TaskEvidence {
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub workspace_path: Option<String>,
    pub validation_json: Option<String>,
    pub executor_output_tail: Option<String>,
}

#[derive(sqlx::FromRow)]
struct AttemptRow {
    id: i64,
    task_id: String,
    attempt_number: i64,
    started_at: String,
    finished_at: String,
    executor_success: Option<i64>,
    exit_code: Option<i64>,
    timed_out: i64,
    permission_denied: i64,
    output_tail: Option<String>,
    validation_verdict: Option<String>,
    validation_json: Option<String>,
    session_id: Option<String>,
    outcome: String,
    error_detail: Option<String>,
}

impl AttemptRow {
    fn into_record(self) -> TaskAttempt {
        TaskAttempt {
            id: self.id,
            task_id: self.task_id,
            attempt_number: self.attempt_number.max(0) as u32,
            started_at: self.started_at,
            finished_at: self.finished_at,
            executor_success: self.executor_success.map(|v| v != 0),
            exit_code: self.exit_code.and_then(|c| i32::try_from(c).ok()),
            timed_out: self.timed_out != 0,
            permission_denied: self.permission_denied != 0,
            output_tail: self.output_tail,
            validation_verdict: self.validation_verdict,
            validation_json: self.validation_json,
            session_id: self.session_id,
            outcome: self.outcome,
            error_detail: self.error_detail,
        }
    }
}

#[derive(sqlx::FromRow)]
struct LogEventRow {
    task_id: String,
    seq: i64,
    attempt: Option<i64>,
    timestamp: Option<String>,
    kind: String,
    stream: Option<String>,
    payload: String,
    role: Option<String>,
    run_number: Option<i64>,
    round_number: Option<i64>,
}

impl LogEventRow {
    fn into_event(self) -> Result<LogEvent> {
        let kind = LogKind::parse(&self.kind).ok_or_else(|| {
            FactoryError::user(format!("unknown log event kind '{}' in database", self.kind))
        })?;
        let payload: Value = serde_json::from_str(&self.payload).unwrap_or_else(|_| {
            Value::Object(serde_json::Map::from_iter([(
                "text".to_string(),
                Value::String(self.payload.clone()),
            )]))
        });
        // Historical rows without recorded role/scope remain unknown rather
        // than being attributed to a role without supporting evidence.
        let role = self.role.as_deref().and_then(LogRole::parse);
        Ok(LogEvent {
            task_id: self.task_id,
            seq: self.seq,
            attempt: self.attempt.and_then(|a| u32::try_from(a).ok()),
            role,
            run: self.run_number.and_then(|r| u32::try_from(r).ok()),
            round: self.round_number.and_then(|r| u32::try_from(r).ok()),
            timestamp: self.timestamp,
            kind,
            stream: self.stream,
            payload,
        })
    }
}

#[derive(sqlx::FromRow)]
struct AdvisorRunRow {
    id: i64,
    run_uid: String,
    task_id: String,
    run_number: i64,
    status: String,
    reviewer_alias: Option<String>,
    policy_json: String,
    max_rounds: i64,
    strict: i64,
    exhaustion_cause: Option<String>,
    spec_identity: String,
    started_at: String,
    finished_at: Option<String>,
}

impl AdvisorRunRow {
    fn into_record(self) -> AdvisorRun {
        AdvisorRun {
            id: self.id,
            run_uid: self.run_uid,
            task_id: self.task_id,
            run_number: self.run_number.max(0) as u32,
            status: self.status,
            reviewer_alias: self.reviewer_alias,
            policy_json: self.policy_json,
            max_rounds: self.max_rounds.max(0) as u32,
            strict: self.strict != 0,
            exhaustion_cause: self.exhaustion_cause,
            spec_identity: self.spec_identity,
            started_at: self.started_at,
            finished_at: self.finished_at,
        }
    }
}

#[derive(sqlx::FromRow)]
struct AdvisorFindingRow {
    id: i64,
    run_id: i64,
    finding_key: String,
    origin: String,
    basis: Option<String>,
    statement: String,
    requirement: String,
    evidence: String,
    location: Option<String>,
    consequence: String,
    expected: String,
    causal_evidence: Option<String>,
    discovered_round: i64,
    discovered_attempt: i64,
    status: String,
    created_at: String,
}

impl AdvisorFindingRow {
    fn into_record(self) -> AdvisorFinding {
        AdvisorFinding {
            id: self.id,
            run_id: self.run_id,
            finding_key: self.finding_key,
            origin: self.origin,
            basis: self.basis,
            statement: self.statement,
            requirement: self.requirement,
            evidence: self.evidence,
            location: self.location,
            consequence: self.consequence,
            expected: self.expected,
            causal_evidence: self.causal_evidence,
            discovered_round: self.discovered_round.max(0) as u32,
            discovered_attempt: self.discovered_attempt.max(0) as u32,
            status: self.status,
            created_at: self.created_at,
        }
    }
}

#[derive(sqlx::FromRow)]
struct AdvisorDecisionRow {
    id: i64,
    run_id: i64,
    finding_key: String,
    round_number: i64,
    decision: String,
    reason: String,
    created_at: String,
}

impl AdvisorDecisionRow {
    fn into_record(self) -> AdvisorDecision {
        AdvisorDecision {
            id: self.id,
            run_id: self.run_id,
            finding_key: self.finding_key,
            round_number: self.round_number.max(0) as u32,
            decision: self.decision,
            reason: self.reason,
            created_at: self.created_at,
        }
    }
}

#[derive(sqlx::FromRow)]
struct AdvisorRepairRow {
    id: i64,
    run_id: i64,
    round_number: i64,
    finding_key: String,
    attempt_number: i64,
    instructions: String,
    created_at: String,
    finished_at: Option<String>,
    attempt_outcome: Option<String>,
    validation_verdict: Option<String>,
    error_detail: Option<String>,
}

impl AdvisorRepairRow {
    fn into_record(self) -> AdvisorRepair {
        AdvisorRepair {
            id: self.id,
            run_id: self.run_id,
            round_number: self.round_number.max(0) as u32,
            finding_key: self.finding_key,
            attempt_number: self.attempt_number.max(0) as u32,
            instructions: self.instructions,
            created_at: self.created_at,
            finished_at: self.finished_at,
            attempt_outcome: self.attempt_outcome,
            validation_verdict: self.validation_verdict,
            error_detail: self.error_detail,
        }
    }
}

#[derive(sqlx::FromRow)]
struct AdvisorReviewRow {
    id: i64,
    run_id: i64,
    round_number: i64,
    mode: String,
    attempt_number: i64,
    started_at: String,
    finished_at: Option<String>,
    status: String,
    verdict: Option<String>,
    error_kind: Option<String>,
    error_detail: Option<String>,
    candidate_identity: String,
    spec_identity: String,
    validation_json: Option<String>,
    context_json: Option<String>,
    response_json: Option<String>,
    repair_context_json: Option<String>,
}

impl AdvisorReviewRow {
    fn into_record(self) -> AdvisorReview {
        AdvisorReview {
            id: self.id,
            run_id: self.run_id,
            round_number: self.round_number.max(0) as u32,
            mode: self.mode,
            attempt_number: self.attempt_number.max(0) as u32,
            started_at: self.started_at,
            finished_at: self.finished_at,
            status: self.status,
            verdict: self.verdict,
            error_kind: self.error_kind,
            error_detail: self.error_detail,
            candidate_identity: self.candidate_identity,
            spec_identity: self.spec_identity,
            validation_json: self.validation_json,
            context_json: self.context_json,
            response_json: self.response_json,
            repair_context_json: self.repair_context_json,
        }
    }
}

#[derive(sqlx::FromRow)]
struct TaskRow {
    id: String,
    project_id: String,
    title: String,
    specification: String,
    state: String,
    submitted_at: String,
    started_at: Option<String>,
    finished_at: Option<String>,
    outcome: Option<String>,
    failure_stage: Option<String>,
    failure_detail: Option<String>,
    branch: Option<String>,
    commit_ref: Option<String>,
    workspace_path: Option<String>,
    validation_json: Option<String>,
    executor_output_tail: Option<String>,
    attempts_used: i64,
    max_attempts: Option<i64>,
    session_id: Option<String>,
    claim_generation: i64,
    depends_on: Option<String>,
    branch_inherited: i64,
    executor_alias: Option<String>,
}

impl TaskRow {
    fn into_record(self) -> TaskRecord {
        TaskRecord {
            id: self.id,
            project_id: self.project_id,
            title: self.title,
            specification: self.specification,
            state: TaskState::parse(&self.state).unwrap_or(TaskState::Failed),
            submitted_at: self.submitted_at,
            started_at: self.started_at,
            finished_at: self.finished_at,
            outcome: self.outcome,
            failure_stage: self.failure_stage.as_deref().and_then(Stage::parse),
            failure_detail: self.failure_detail,
            branch: self.branch,
            commit: self.commit_ref,
            workspace_path: self.workspace_path,
            validation_json: self.validation_json,
            executor_output_tail: self.executor_output_tail,
            attempts_used: self.attempts_used.max(0) as u32,
            max_attempts: self.max_attempts.and_then(|n| u32::try_from(n).ok()),
            session_id: self.session_id,
            claim_generation: self.claim_generation,
            depends_on: self.depends_on,
            follow_ups: Vec::new(),
            branch_inherited: self.branch_inherited != 0,
            executor_alias: self.executor_alias,
        }
    }
}

pub fn ts_display(iso: &str) -> String {
    parse_ts(iso).format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

/// Result states rest at `terminal`; surface the recorded result as the
/// effective state so CLI and MCP agree (R17, A25).
pub fn display_state(t: &TaskRecord) -> String {
    match t.outcome.as_deref() {
        Some(o) if o.starts_with("completed") || o == "SUCCEEDED" || o == "succeeded" => {
            "completed".to_string()
        }
        Some("failed")
        | Some("interrupted")
        | Some("EXHAUSTED")
        | Some("ERROR")
        | Some("exhausted")
        | Some("error") => "failed".to_string(),
        Some("withdrawn by owner") => "withdrawn".to_string(),
        Some("skipped") => "skipped".to_string(),
        Some("cancelled") => "cancelled".to_string(),
        _ => t.state.as_str().to_string(),
    }
}
