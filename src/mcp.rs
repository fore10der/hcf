use rmcp::handler::server::wrapper::Json;
use rmcp::model::{ErrorData, ErrorCode};
use rmcp::{tool, tool_router, ServiceExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::FactoryError;
use crate::log_event::{kinds_for_category, LogEvent, LogQuery};
use crate::projects::Projects;
use crate::storage::{display_state, Store, TaskRecord};

/// Local MCP server over stdio (R10). The discussion client manages this
/// process; there is no HTTP endpoint.
#[derive(Clone)]
pub struct FactoryServer {
    store: Store,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SubmitTaskArgs {
    /// Registered project identifier, e.g. "career-ops"
    pub project: String,
    /// Short human-readable title for the implementation task
    pub title: String,
    /// Standalone Markdown implementation specification
    pub specification: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Receipt {
    pub task_id: String,
    pub project: String,
    pub status: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListTasksArgs {
    /// Optional project identifier to filter by
    #[serde(default)]
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TaskIdArgs {
    /// Task identifier, e.g. "TASK-042"
    pub task_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TaskLogsArgs {
    /// Task identifier, e.g. "TASK-042"
    pub task_id: String,
    /// Return only events with sequence number greater than this value
    #[serde(default)]
    pub after_seq: Option<i64>,
    /// Restrict to one execution attempt
    #[serde(default)]
    pub attempt: Option<u32>,
    /// Category filter: all, tools, validation, messages, output, lifecycle, thinking
    #[serde(default)]
    pub category: Option<String>,
    /// Maximum events to return (default 200, capped at 1000)
    #[serde(default)]
    pub limit: Option<u32>,
    /// Include agent thinking events in unfiltered retrieval (default true;
    /// set false to exclude them, or use category "thinking" alone)
    #[serde(default = "default_include_thinking")]
    pub include_thinking: bool,
}

fn default_include_thinking() -> bool {
    true
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct TaskLogsPage {
    pub task_id: String,
    pub events: Vec<LogEvent>,
    /// Pass as `after_seq` to retrieve the next page
    pub next_seq: i64,
    pub has_more: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ProjectInfo {
    pub id: String,
    pub name: String,
    pub repo_path: String,
    pub base_branch: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct TaskSummary {
    pub id: String,
    pub project: String,
    pub title: String,
    pub state: String,
    pub outcome: Option<String>,
    pub submitted_at: String,
    pub attempts_used: u32,
    pub max_attempts: Option<u32>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct TaskDetail {
    pub id: String,
    pub project: String,
    pub title: String,
    pub specification: String,
    pub state: String,
    pub outcome: Option<String>,
    pub submitted_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub failure_stage: Option<String>,
    pub failure_detail: Option<String>,
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub workspace_path: Option<String>,
    pub validation: Vec<serde_json::Value>,
    pub validation_verdict: Option<String>,
    pub validation_skipped: bool,
    pub attempts_used: u32,
    pub max_attempts: Option<u32>,
    pub session_id: Option<String>,
    pub attempts: Vec<crate::storage::TaskAttempt>,
    pub events: Vec<crate::storage::TaskEvent>,
}

fn to_error(e: FactoryError) -> ErrorData {
    let msg = e.to_string();
    match e {
        FactoryError::UnknownProject { .. }
        | FactoryError::UnknownTask(_)
        | FactoryError::User(_)
        | FactoryError::WithdrawRejected { .. }
        | FactoryError::InvalidConfig { .. }
        | FactoryError::UnsupportedOperation { .. } => {
            ErrorData::new(ErrorCode::INVALID_PARAMS, msg, None)
        }
        _ => ErrorData::new(ErrorCode::INTERNAL_ERROR, msg, None),
    }
}

fn summary(t: TaskRecord) -> TaskSummary {
    let state = display_state(&t);
    TaskSummary {
        id: t.id,
        project: t.project_id,
        title: t.title,
        state,
        outcome: t.outcome,
        submitted_at: t.submitted_at,
        attempts_used: t.attempts_used,
        max_attempts: t.max_attempts,
    }
}

fn detail(
    t: TaskRecord,
    events: Vec<crate::storage::TaskEvent>,
    attempts: Vec<crate::storage::TaskAttempt>,
) -> TaskDetail {
    let state = display_state(&t);
    let report = t
        .validation_json
        .as_deref()
        .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok());
    let validation = report
        .as_ref()
        .and_then(|v| v.get("results").and_then(|r| r.as_array()).cloned())
        .unwrap_or_default();
    let validation_skipped = report
        .as_ref()
        .and_then(|v| v.get("skipped").and_then(|s| s.as_bool()))
        .unwrap_or(false);
    let validation_verdict = report
        .as_ref()
        .and_then(|v| v.get("verdict"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    TaskDetail {
        id: t.id.clone(),
        project: t.project_id,
        title: t.title,
        specification: t.specification,
        state,
        outcome: t.outcome,
        submitted_at: t.submitted_at,
        started_at: t.started_at,
        finished_at: t.finished_at,
        failure_stage: t.failure_stage.map(|s| s.as_str().to_string()),
        failure_detail: t.failure_detail,
        branch: t.branch,
        commit: t.commit,
        workspace_path: t.workspace_path,
        validation,
        validation_verdict,
        validation_skipped,
        attempts_used: t.attempts_used,
        max_attempts: t.max_attempts,
        session_id: t.session_id,
        attempts,
        events,
    }
}

#[tool_router]
impl FactoryServer {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    #[tool(description = "List repositories registered with the factory")]
    async fn list_projects(&self) -> Result<Json<Vec<ProjectInfo>>, ErrorData> {
        let projects = self
            .store
            .list_projects()
            .await
            .map_err(to_error)?
            .into_iter()
            .map(|p| ProjectInfo {
                id: p.id,
                name: p.name,
                repo_path: p.repo_path,
                base_branch: p.base_branch,
            })
            .collect();
        Ok(Json(projects))
    }

    #[tool(description = "Submit a Markdown implementation specification to a registered project's inbox")]
    async fn submit_task(
        &self,
        Parameters(args): Parameters<SubmitTaskArgs>,
    ) -> Result<Json<Receipt>, ErrorData> {
        let projects = Projects::new(&self.store);
        let task = projects
            .submit(&args.project, &args.title, &args.specification)
            .await
            .map_err(to_error)?;
        Ok(Json(Receipt {
            task_id: task.id,
            project: task.project_id,
            status: "queued".to_string(),
        }))
    }

    #[tool(description = "List tasks in the inbox with their current states")]
    async fn list_tasks(
        &self,
        Parameters(args): Parameters<ListTasksArgs>,
    ) -> Result<Json<Vec<TaskSummary>>, ErrorData> {
        if let Some(p) = &args.project {
            if self.store.get_project(p).await.map_err(to_error)?.is_none() {
                let projects = self.store.list_projects().await.map_err(to_error)?;
                return Err(to_error(FactoryError::UnknownProject {
                    name: p.clone(),
                    available: projects.into_iter().map(|x| x.id).collect(),
                }));
            }
        }
        let tasks = self
            .store
            .list_tasks(args.project.as_deref())
            .await
            .map_err(to_error)?
            .into_iter()
            .map(summary)
            .collect();
        Ok(Json(tasks))
    }

    #[tool(description = "Retrieve full task details including execution results")]
    async fn get_task(
        &self,
        Parameters(args): Parameters<TaskIdArgs>,
    ) -> Result<Json<TaskDetail>, ErrorData> {
        let task = self
            .store
            .get_task(&args.task_id)
            .await
            .map_err(to_error)?
            .ok_or_else(|| ErrorData::new(ErrorCode::INVALID_PARAMS, format!("unknown task '{}'; inspect `list_tasks` for valid identifiers", args.task_id), None))?;
        let events = self.store.task_events(&args.task_id).await.map_err(to_error)?;
        let attempts = self
            .store
            .task_attempts(&args.task_id)
            .await
            .map_err(to_error)?;
        Ok(Json(detail(task, events, attempts)))
    }

    #[tool(description = "Retrieve structured task execution logs with sequence-based pagination, attempt/category filters, and explicit thinking access")]
    async fn get_task_logs(
        &self,
        Parameters(args): Parameters<TaskLogsArgs>,
    ) -> Result<Json<TaskLogsPage>, ErrorData> {
        let task = self
            .store
            .get_task(&args.task_id)
            .await
            .map_err(to_error)?
            .ok_or_else(|| {
                ErrorData::new(
                    ErrorCode::INVALID_PARAMS,
                    format!(
                        "unknown task '{}'; inspect `list_tasks` for valid identifiers",
                        args.task_id
                    ),
                    None,
                )
            })?;
        let category = args.category.as_deref().unwrap_or("all");
        let kinds = kinds_for_category(category, args.include_thinking).map_err(to_error)?;
        let limit = args.limit.unwrap_or(200).clamp(1, 1000) as usize;
        let after_seq = args.after_seq.unwrap_or(0).max(0);
        let query = LogQuery {
            after_seq,
            attempt: args.attempt,
            kinds,
            tail: None,
            limit: Some(limit + 1),
        };
        let mut events = self
            .store
            .query_task_logs(&task.id, &query)
            .await
            .map_err(to_error)?;
        let has_more = events.len() > limit;
        if has_more {
            events.truncate(limit);
        }
        let next_seq = events.last().map(|event| event.seq).unwrap_or(after_seq);
        Ok(Json(TaskLogsPage {
            task_id: task.id,
            events,
            next_seq,
            has_more,
        }))
    }

    #[tool(description = "Withdraw a queued task; running tasks are never interrupted")]
    async fn remove_task(
        &self,
        Parameters(args): Parameters<TaskIdArgs>,
    ) -> Result<Json<Receipt>, ErrorData> {
        let task = self.store.withdraw_task(&args.task_id).await.map_err(to_error)?;
        Ok(Json(Receipt {
            task_id: task.id,
            project: task.project_id,
            status: "withdrawn".to_string(),
        }))
    }
}

// `Parameters` wrapper lives in rmcp::handler::server::wrapper.
use rmcp::handler::server::wrapper::Parameters;

#[rmcp::tool_handler]
impl rmcp::ServerHandler for FactoryServer {}

/// Serve MCP over stdio until the client disconnects (R10).
pub async fn serve(store: Store) -> anyhow::Result<()> {
    let service = FactoryServer::new(store).serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}
