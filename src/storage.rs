use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use std::path::Path;

use crate::error::{FactoryError, Result};
use crate::task::{Stage, TaskState};

pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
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
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct TaskEvent {
    pub task_id: String,
    pub at: String,
    pub kind: String,
    pub detail: Option<String>,
}

#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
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

const SCHEMA_VERSION: i64 = 1;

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
        let store = Store { pool };
        store.migrate().await?;
        Ok(store)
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
        match current {
            0 => {
                let mut tx = self.pool.begin().await?;
                // sqlx prepares one statement at a time; run each DDL
                // statement of the migration separately.
                for stmt in MIGRATION_V1.split(';') {
                    if !stmt.trim().is_empty() {
                        sqlx::query(stmt).execute(&mut *tx).await?;
                    }
                }
                sqlx::query("INSERT INTO schema_version (version) VALUES (?)")
                    .bind(SCHEMA_VERSION)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                tracing::info!("initialized schema version {SCHEMA_VERSION}");
            }
            v if v > SCHEMA_VERSION => {
                return Err(FactoryError::user(format!(
                    "database schema version {v} is newer than this application supports ({SCHEMA_VERSION}); update the factory executable"
                )));
            }
            v if v < SCHEMA_VERSION => {
                // Future incremental migrations land here (R5).
                let mut tx = self.pool.begin().await?;
                sqlx::query("INSERT INTO schema_version (version) VALUES (?)")
                    .bind(SCHEMA_VERSION)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                tracing::info!("migrated schema {v} -> {SCHEMA_VERSION}");
            }
            _ => {}
        }
        Ok(())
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
        let mut tx = self.pool.begin().await?;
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
        let row = sqlx::query_as::<_, TaskRow>(
            "SELECT id, project_id, title, specification, state, submitted_at, started_at,
                    finished_at, outcome, failure_stage, failure_detail, branch, commit_ref,
                    workspace_path, validation_json, executor_output_tail
             FROM tasks WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(TaskRow::into_record))
    }

    /// Withdraw a queued task; rejects any other current state (R18).
    pub async fn withdraw_task(&self, id: &str) -> Result<TaskRecord> {
        let task = self
            .get_task(id)
            .await?
            .ok_or_else(|| FactoryError::UnknownTask(id.to_string()))?;
        if task.state != TaskState::Queued {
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
            sqlx::query_as::<_, TaskRow>(
                "SELECT id, project_id, title, specification, state, submitted_at, started_at,
                        finished_at, outcome, failure_stage, failure_detail, branch, commit_ref,
                        workspace_path, validation_json, executor_output_tail
                 FROM tasks WHERE project_id = ? ORDER BY submitted_at, id",
            )
            .bind(pid)
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query_as::<_, TaskRow>(
                "SELECT id, project_id, title, specification, state, submitted_at, started_at,
                        finished_at, outcome, failure_stage, failure_detail, branch, commit_ref,
                        workspace_path, validation_json, executor_output_tail
                 FROM tasks ORDER BY submitted_at, id",
            )
            .fetch_all(&self.pool)
            .await?
        };
        Ok(rows.into_iter().map(TaskRow::into_record).collect())
    }

    /// Atomically claim the oldest eligible queued task (R20/R21/R32).
    ///
    /// The single UPDATE ... WHERE state='queued' statement is the atomic
    /// claim: concurrent pollers cannot both move the same row out of queued.
    pub async fn claim_next_task(&self) -> Result<Option<TaskRecord>> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query_as::<_, TaskRow>(
            "SELECT id, project_id, title, specification, state, submitted_at, started_at,
                    finished_at, outcome, failure_stage, failure_detail, branch, commit_ref,
                    workspace_path, validation_json, executor_output_tail
             FROM tasks WHERE state = 'queued' ORDER BY submitted_at, id LIMIT 1",
        )
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };
        let at = now_iso();
        let updated = sqlx::query(
            "UPDATE tasks SET state = 'running', started_at = ?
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
        tx.commit().await?;
        let mut rec = row.into_record();
        rec.state = TaskState::Running;
        rec.started_at = Some(at);
        Ok(Some(rec))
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
        let mut tx = self.pool.begin().await?;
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
        tx.commit().await?;
        Ok(())
    }

    /// Record final evidence for a result state, then move it to Terminal.
    #[allow(clippy::too_many_arguments)]
    pub async fn finish(
        &self,
        id: &str,
        result: TaskState,
        outcome: Option<&str>,
        failure: Option<(Stage, &str)>,
        evidence: Option<&TaskEvidence>,
    ) -> Result<()> {
        if !result.is_result() {
            return Err(FactoryError::user(format!(
                "{:?} is not a result state",
                result
            )));
        }
        let at = now_iso();
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE tasks SET state = ?, finished_at = ?, outcome = ?,
                    failure_stage = ?, failure_detail = ?,
                    branch = COALESCE(?, branch),
                    commit_ref = COALESCE(?, commit_ref),
                    workspace_path = COALESCE(?, workspace_path),
                    validation_json = COALESCE(?, validation_json),
                    executor_output_tail = COALESCE(?, executor_output_tail)
             WHERE id = ?",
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
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO task_events (task_id, at, kind, detail) VALUES (?, ?, ?, ?)",
        )
        .bind(id)
        .bind(&at)
        .bind(format!("result_{}", result.as_str()))
        .bind(failure.map(|(s, d)| format!("{}: {}", s.as_str(), d)))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        // Result states transition to Terminal once evidence is recorded.
        self.transition(id, result, TaskState::Terminal, None).await?;
        Ok(())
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
    /// never silently completed or automatically re-queued.
    pub async fn reconcile_interrupted(&self) -> Result<Vec<TaskRecord>> {
        let rows = sqlx::query_as::<_, TaskRow>(
            "SELECT id, project_id, title, specification, state, submitted_at, started_at,
                    finished_at, outcome, failure_stage, failure_detail, branch, commit_ref,
                    workspace_path, validation_json, executor_output_tail
             FROM tasks WHERE state IN ('running', 'validating') ORDER BY submitted_at, id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut interrupted = Vec::new();
        for row in rows {
            let rec = row.into_record();
            let from = rec.state;
            // Running -> Failed directly; Validating -> Failed.
            self.transition(
                &rec.id,
                from,
                TaskState::Failed,
                Some("worker interrupted during execution"),
            )
            .await?;
            self.finish(
                &rec.id,
                TaskState::Failed,
                Some("interrupted"),
                Some((Stage::Execution, "worker interrupted during execution")),
                None,
            )
            .await?;
            if let Some(mut t) = self.get_task(&rec.id).await? {
                t.state = TaskState::Failed; // report pre-terminal view
                interrupted.push(t);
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

    pub async fn set_validating(&self, id: &str) -> Result<()> {
        self.transition(id, TaskState::Running, TaskState::Validating, None)
            .await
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
        Some(o) if o.starts_with("completed") => "completed".to_string(),
        Some("failed") | Some("interrupted") => "failed".to_string(),
        Some("withdrawn by owner") => "withdrawn".to_string(),
        _ => t.state.as_str().to_string(),
    }
}
