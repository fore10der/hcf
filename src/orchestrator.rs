use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::ProjectConfig;
use crate::error::{FactoryError, Result};
use crate::executor::{build_executor_prompt, ExecutionRequest, Executor};
use crate::git::Git;
use crate::storage::{Store, TaskEvidence, TaskRecord};
use crate::task::{Stage, TaskState};
use crate::validation::run_validation;
use crate::{paths, validation};

/// Runs submitted tasks end to end: workspace, executor, validation, commit.
///
/// Transport-agnostic (CLI/MCP only submit) and executor-agnostic through
/// the [`Executor`] trait (R3, A3).
pub struct Orchestrator {
    pub store: Store,
    pub git: Git,
    pub executor: Arc<dyn Executor>,
}

/// Workspace layout for one task:
/// `<worktrees_root>/<project>/<task>/worktree` plus `specification.md`.
pub struct TaskWorkspace {
    pub dir: PathBuf,
    pub worktree: PathBuf,
    pub branch: String,
    pub base_rev: String,
}

impl TaskWorkspace {
    pub fn new(project_id: &str, task_id: &str, title: &str) -> Result<Self> {
        let slug = slug::slugify(title);
        let slug = if slug.is_empty() { "task".to_string() } else { slug };
        let slug = slug.chars().take(40).collect::<String>();
        let slug = slug.trim_matches('-').to_string();
        let branch = format!("factory/{task_id}-{slug}");
        let dir = paths::worktrees_root()?.join(project_id).join(task_id);
        Ok(Self {
            worktree: dir.join("worktree"),
            dir,
            branch,
            base_rev: String::new(),
        })
    }
}

impl Orchestrator {
    pub fn new(store: Store, git: Git, executor: Arc<dyn Executor>) -> Self {
        Self { store, git, executor }
    }

    /// Execute one claimed task through all stages, recording every failure
    /// with its stage (R34). Never returns Err for task-level failures; only
    /// for storage-level problems.
    pub async fn run_task(&self, task: TaskRecord) -> Result<()> {
        tracing::info!("task {} starting execution", task.id);
        match self.run_pipeline(&task).await {
            Ok(()) => Ok(()),
            Err(PipelineFailure::Stage { stage, detail, evidence }) => {
                tracing::warn!("task {} failed at {}: {detail}", task.id, stage.as_str());
                self.fail(&task.id, stage, &detail, evidence).await
            }
            Err(PipelineFailure::Setup { stage, detail }) => {
                // Failed before any workspace evidence existed.
                tracing::warn!("task {} failed at {}: {detail}", task.id, stage.as_str());
                self.fail(&task.id, stage, &detail, None).await
            }
        }
    }

    async fn run_pipeline(&self, task: &TaskRecord) -> std::result::Result<(), PipelineFailure> {
        // --- Stage: workspace creation (R24, R34) ---
        let project = self
            .store
            .get_project(&task.project_id)
            .await
            .map_err(|e| setup(Stage::WorkspaceCreation, e.to_string()))?
            .ok_or_else(|| {
                setup(
                    Stage::WorkspaceCreation,
                    format!("registered project '{}' no longer exists", task.project_id),
                )
            })?;
        let config = ProjectConfig::load(Path::new(&project.repo_path)).map_err(|e| {
            setup(Stage::WorkspaceCreation, format!("invalid configuration: {e}"))
        })?;

        let mut ws = TaskWorkspace::new(&project.id, &task.id, &task.title)
            .map_err(|e| setup(Stage::WorkspaceCreation, e.to_string()))?;
        let repo = Path::new(&project.repo_path);

        // Workspace recovery shared by resume and retry (A: continue the
        // same task, never a fresh checkout): reuse the existing dirty
        // worktree, recreate it from the existing branch, or initialize
        // normally when the failure preceded workspace creation.
        let recovery = if let Some(branch) = task.branch.as_deref() {
            ws.branch = branch.to_string();
            if !self
                .git
                .branch_exists(repo, &ws.branch)
                .await
                .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?
            {
                // Branch was removed (e.g. manually); start over from base.
                None
            } else if self
                .git
                .worktree_registered(repo, &ws.worktree)
                .await
                .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?
            {
                Some("reusing existing worktree on branch")
            } else {
                self.git
                    .add_worktree(repo, &ws.worktree, &ws.branch)
                    .await
                    .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
                Some("recreated worktree from branch")
            }
        } else {
            None
        };
        match recovery {
            Some(note) => {
                ws.base_rev = self
                    .git
                    .rev_parse(repo, &ws.branch)
                    .await
                    .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
                self.store
                    .set_workspace(&task.id, &ws.dir.display().to_string(), &ws.branch)
                    .await
                    .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
                self.store
                    .record_event(&task.id, "workspace_reused", &format!("{note} {}", ws.branch))
                    .await?;
            }
            None => {
                let base_rev = self
                    .git
                    .create_branch(repo, &ws.branch, &config.project.base_branch)
                    .await
                    .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
                ws.base_rev = base_rev;
                self.git
                    .add_worktree(repo, &ws.worktree, &ws.branch)
                    .await
                    .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
                self.store
                    .set_workspace(&task.id, &ws.dir.display().to_string(), &ws.branch)
                    .await
                    .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
                self.store
                    .record_event(
                        &task.id,
                        "workspace_created",
                        &format!("branch {} from {} ({})", ws.branch, config.project.base_branch, ws.base_rev),
                    )
                    .await?;
            }
        }

        // --- Stage: executor startup + execution (R28-R30) ---
        // Full specification lives beside the worktree so it never appears
        // in the implementation diff. The prompt always prepends mandatory
        // Factory Git ownership rules (R1), independent of the submission.
        let spec_path = ws.dir.join("specification.md");
        let executor_prompt = build_executor_prompt(&task.specification);
        std::fs::write(&spec_path, &executor_prompt)
            .map_err(|e| stage_fail(Stage::Execution, e.to_string(), &ws))?;
        let head_before = self
            .git
            .rev_parse(&ws.worktree, "HEAD")
            .await
            .map_err(|e| {
                stage_fail(
                    Stage::ChangeVerification,
                    format!("failed to record worktree HEAD before execution: {e}"),
                    &ws,
                )
            })?;
        let req = ExecutionRequest {
            task_id: task.id.clone(),
            worktree: ws.worktree.clone(),
            specification: executor_prompt,
            spec_path,
            config: config.clone(),
        };
        let outcome = match self.executor.execute(req).await {
            Ok(o) => o,
            Err(FactoryError::ExecutorStartup { command, message }) => {
                return Err(stage_fail(
                    Stage::ExecutorStartup,
                    format!("command '{command}': {message}"),
                    &ws,
                ));
            }
            Err(FactoryError::Secret(message)) => {
                return Err(stage_fail(Stage::ExecutorStartup, message, &ws));
            }
            Err(e) => return Err(stage_fail(Stage::Execution, e.to_string(), &ws)),
        };
        let evidence_tail = (!outcome.output.is_empty()).then(|| outcome.output.clone());
        self.store
            .record_event(
                &task.id,
                "executor_finished",
                &format!(
                    "success={} timed_out={} permission_denied={} exit={:?}",
                    outcome.success, outcome.timed_out, outcome.permission_denied, outcome.exit_code
                ),
            )
            .await?;

        // Defensive verification (R4): executors must not change HEAD.
        // Check before change verification so a committed implementation is
        // reported as a Git ownership violation, never as "no changes".
        let head_after = self
            .git
            .rev_parse(&ws.worktree, "HEAD")
            .await
            .map_err(|e| {
                stage_fail_evidence(
                    Stage::ChangeVerification,
                    format!("failed to record worktree HEAD after execution: {e}"),
                    &ws,
                    evidence_tail.clone(),
                )
            })?;
        if head_after != head_before {
            return Err(stage_fail_evidence(
                Stage::ChangeVerification,
                format!(
                    "Executor modified Git history: HEAD changed from {head_before} to {head_after}"
                ),
                &ws,
                evidence_tail,
            ));
        }

        if outcome.timed_out {
            return Err(stage_fail_evidence(
                Stage::ExecutionTimeout,
                format!(
                    "executor exceeded {}s and was terminated",
                    config.executor.timeout_seconds
                ),
                &ws,
                evidence_tail,
            ));
        }
        if outcome.permission_denied {
            return Err(stage_fail_evidence(
                Stage::PermissionEnforcement,
                "executor attempted a non-permitted operation".to_string(),
                &ws,
                evidence_tail,
            ));
        }
        if !outcome.success {
            return Err(stage_fail_evidence(
                Stage::Execution,
                format!("executor exited with code {:?}", outcome.exit_code),
                &ws,
                evidence_tail,
            ));
        }

        // --- Stage: change verification (R32) before validation ---
        let changed = self
            .git
            .has_changes(&ws.worktree)
            .await
            .map_err(|e| stage_fail(Stage::ChangeVerification, e.to_string(), &ws))?;
        if !changed {
            return Err(stage_fail_evidence(
                Stage::ChangeVerification,
                "executor produced no implementation changes".to_string(),
                &ws,
                evidence_tail.clone(),
            ));
        }

        // --- Stage: validation (R31) ---
        self.store.set_validating(&task.id).await?;
        let report = run_validation(&ws.worktree, &config.validation.commands)
            .await
            .map_err(|e| stage_fail(Stage::Validation, e.to_string(), &ws))?;
        let validation_json = serde_json::to_string(&report).ok();
        if !report.passed {
            let failed: Vec<String> = report
                .results
                .iter()
                .filter(|r| !r.passed)
                .map(|r| format!("'{}' (exit {:?})", r.command, r.exit_code))
                .collect();
            return Err(stage_fail_full(
                Stage::Validation,
                format!("validation failed: {}", failed.join(", ")),
                &ws,
                validation_json,
                evidence_tail,
            ));
        }

        // --- Stage: commit creation (R32) ---
        let message = format!("factory({}): {}", task.id, task.title);
        let commit = match self.git.commit_all(&ws.worktree, &message).await {
            Ok(c) => c,
            Err(e) => {
                return Err(stage_fail_full(
                    Stage::CommitCreation,
                    e.to_string(),
                    &ws,
                    validation_json,
                    evidence_tail,
                ));
            }
        };

        // --- Finalize (R26): remove worktree, keep branch, record refs ---
        if let Err(e) = self.git.remove_worktree(repo, &ws.worktree).await {
            tracing::warn!("worktree removal failed for {}: {e}", task.id);
            self.store
                .record_event(&task.id, "worktree_removal_failed", &e.to_string())
                .await?;
        }
        let evidence = TaskEvidence {
            branch: Some(ws.branch.clone()),
            commit: Some(commit.clone()),
            workspace_path: Some(ws.dir.display().to_string()),
            validation_json,
            executor_output_tail: evidence_tail,
        };
        let outcome_note = if config.validation.commands.is_empty() {
            "completed (no validation commands configured)".to_string()
        } else {
            "completed; validation passed".to_string()
        };
        self.store
            .finish(&task.id, TaskState::Completed, Some(&outcome_note), None, Some(&evidence))
            .await?;
        self.store
            .record_event(&task.id, "delivered", &format!("branch {} commit {}", ws.branch, commit))
            .await?;
        tracing::info!("task {} completed on branch {} ({})", task.id, ws.branch, commit);
        Ok(())
    }

    /// Running/Validating -> Failed -> Terminal with stage evidence (R34).
    async fn fail(
        &self,
        id: &str,
        stage: Stage,
        detail: &str,
        evidence: Option<TaskEvidence>,
    ) -> Result<()> {
        self.store
            .finish(id, TaskState::Failed, Some("failed"), Some((stage, detail)), evidence.as_ref())
            .await
    }
}

enum PipelineFailure {
    Stage {
        stage: Stage,
        detail: String,
        evidence: Option<TaskEvidence>,
    },
    Setup {
        stage: Stage,
        detail: String,
    },
}


/// Storage-level failures during a task become setup failures.
impl From<FactoryError> for PipelineFailure {
    fn from(e: FactoryError) -> Self {
        PipelineFailure::Setup {
            stage: Stage::Execution,
            detail: e.to_string(),
        }
    }
}
fn setup(stage: Stage, detail: String) -> PipelineFailure {
    PipelineFailure::Setup { stage, detail }
}

fn stage_fail(stage: Stage, detail: String, ws: &TaskWorkspace) -> PipelineFailure {
    PipelineFailure::Stage {
        stage,
        detail,
        evidence: Some(workspace_evidence(ws, None, None)),
    }
}

fn stage_fail_evidence(
    stage: Stage,
    detail: String,
    ws: &TaskWorkspace,
    output_tail: Option<String>,
) -> PipelineFailure {
    PipelineFailure::Stage {
        stage,
        detail,
        evidence: Some(workspace_evidence(ws, None, output_tail)),
    }
}

fn stage_fail_full(
    stage: Stage,
    detail: String,
    ws: &TaskWorkspace,
    validation_json: Option<String>,
    output_tail: Option<String>,
) -> PipelineFailure {
    PipelineFailure::Stage {
        stage,
        detail,
        evidence: Some(workspace_evidence(ws, validation_json, output_tail)),
    }
}

fn workspace_evidence(
    ws: &TaskWorkspace,
    validation_json: Option<String>,
    output_tail: Option<String>,
) -> TaskEvidence {
    TaskEvidence {
        branch: Some(ws.branch.clone()),
        commit: None,
        workspace_path: Some(ws.dir.display().to_string()),
        validation_json,
        executor_output_tail: output_tail,
    }
}

/// Convenience alias used by the orchestrator.
pub type ValidationReport = validation::ValidationReport;
