use rmcp::handler::server::wrapper::Json;
use rmcp::model::{ErrorData, ErrorCode};
use rmcp::{tool, tool_router, ServiceExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::FactoryError;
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
    }
}

fn detail(t: TaskRecord, events: Vec<crate::storage::TaskEvent>) -> TaskDetail {
    let state = display_state(&t);
    let validation = t
        .validation_json
        .as_deref()
        .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok())
        .and_then(|v| v.get("results").and_then(|r| r.as_array()).cloned())
        .unwrap_or_default();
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
        Ok(Json(detail(task, events)))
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
