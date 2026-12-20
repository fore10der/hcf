use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::ProjectConfig;
use crate::error::{FactoryError, Result};
use crate::executor::{
    build_executor_prompt, build_repair_prompt, ExecutionOutcome, ExecutionRequest, Executor,
    SessionRequest,
};
use crate::git::Git;
use crate::log_event::LogKind;
use crate::log_reporter::LogReporter;
use crate::storage::{now_iso, NewAttempt, Store, TaskEvidence, TaskRecord};
use crate::task::{Stage, TaskState};
use crate::validation::{
    run_validation_with_log, FailureReport, ValidationReport, ValidationVerdict,
};
use crate::paths;

/// Runs submitted tasks end to end: workspace, bounded execute/validate/repair
/// loop, independent validation, and Factory-owned commit.
///
/// Transport-agnostic (CLI/MCP only submit) and executor-agnostic through
/// the [`Executor`] trait (R1).
pub struct Orchestrator {
    pub store: Store,
    pub git: Git,
    pub executor: Arc<dyn Executor>,
}

/// Workspace layout for one task:
/// `<worktrees_root>/<project>/<task>/worktree` plus `specification.md` and
/// `session/`.
pub struct TaskWorkspace {
    pub dir: PathBuf,
    pub worktree: PathBuf,
    pub branch: String,
    pub base_rev: String,
}

impl TaskWorkspace {
    pub fn new(project_id: &str, task_id: &str, title: &str) -> Result<Self> {
        let slug = slug::slugify(title);
        let slug = if slug.is_empty() {
            "task".to_string()
        } else {
            slug
        };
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

    pub fn session_dir(&self) -> PathBuf {
        self.dir.join("session")
    }
}

#[derive(Debug, Clone, Copy)]
enum FailureOutcome {
    Exhausted,
    Error,
}

impl FailureOutcome {
    fn as_str(self) -> &'static str {
        match self {
            FailureOutcome::Exhausted => "EXHAUSTED",
            FailureOutcome::Error => "ERROR",
        }
    }
}

impl Orchestrator {
    pub fn new(store: Store, git: Git, executor: Arc<dyn Executor>) -> Self {
        Self {
            store,
            git,
            executor,
        }
    }

    /// Execute one claimed task through workspace preparation and the
    /// bounded execute/validate/repair controller. Never returns Err for
    /// task-level failures; only for storage-level problems.
    pub async fn run_task(&self, task: TaskRecord) -> Result<()> {
        tracing::info!("task {} starting execution", task.id);
        let reporter = LogReporter::start(self.store.clone(), &task.id).await?;
        match self.run_pipeline(&task, &reporter).await {
            Ok(()) => {
                if let Err(e) = reporter.finish().await {
                    tracing::error!("task {} log finalization failed: {e}", task.id);
                    return Err(e);
                }
                Ok(())
            }
            Err(PipelineFailure::Stage {
                stage,
                detail,
                evidence,
                outcome,
            }) => {
                let detail = self
                    .finalize_failure_log(&task.id, &reporter, outcome.as_str(), stage, &detail)
                    .await;
                tracing::warn!(
                    "task {} ended {} at {}: {detail}",
                    task.id,
                    outcome.as_str(),
                    stage.as_str()
                );
                self.store
                    .finish(
                        &task.id,
                        TaskState::Failed,
                        Some(outcome.as_str()),
                        Some((stage, &detail)),
                        evidence.as_ref(),
                    )
                    .await
            }
            Err(PipelineFailure::Setup { stage, detail }) => {
                let detail = self
                    .finalize_failure_log(&task.id, &reporter, "ERROR", stage, &detail)
                    .await;
                tracing::warn!("task {} error at {}: {detail}", task.id, stage.as_str());
                self.store
                    .finish(
                        &task.id,
                        TaskState::Failed,
                        Some("ERROR"),
                        Some((stage, &detail)),
                        None,
                    )
                    .await
            }
        }
    }

    async fn finalize_failure_log(
        &self,
        task_id: &str,
        reporter: &Arc<LogReporter>,
        outcome: &str,
        stage: Stage,
        detail: &str,
    ) -> String {
        let _ = reporter
            .emit(
                LogKind::TaskFinished,
                None,
                serde_json::json!({
                    "outcome": outcome,
                    "state": "failed",
                    "failure_stage": stage.as_str(),
                    "failure_detail": detail,
                }),
            )
            .await;
        match reporter.finish().await {
            Ok(()) => detail.to_string(),
            Err(e) => {
                let combined = format!("{detail}; task log persistence failed: {e}");
                tracing::error!("task {task_id} {combined}");
                combined
            }
        }
    }

    async fn run_pipeline(
        &self,
        task: &TaskRecord,
        reporter: &Arc<LogReporter>,
    ) -> std::result::Result<(), PipelineFailure> {
        // --- Stage: workspace preparation ---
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
            setup(
                Stage::WorkspaceCreation,
                format!("invalid configuration: {e}"),
            )
        })?;

        let mut ws = TaskWorkspace::new(&project.id, &task.id, &task.title)
            .map_err(|e| setup(Stage::WorkspaceCreation, e.to_string()))?;
        let repo = Path::new(&project.repo_path);

        // Workspace recovery shared by resume, retry, and repair attempts:
        // reuse the existing dirty worktree, recreate it from the existing
        // branch, or initialize normally when the failure preceded creation.
        let recovery = if let Some(branch) = task.branch.as_deref() {
            ws.branch = branch.to_string();
            if !self
                .git
                .branch_exists(repo, &ws.branch)
                .await
                .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?
            {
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
                    .await
                    .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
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
                        &format!(
                            "branch {} from {} ({})",
                            ws.branch, config.project.base_branch, ws.base_rev
                        ),
                    )
                    .await
                    .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
            }
        }

        // Original specification is written once and never rewritten across
        // attempts, preserving the immutable submitted task.
        let spec_path = ws.dir.join("specification.md");
        let has_validation = !config.validation.commands.is_empty();
        let initial_prompt = build_executor_prompt(&task.specification, has_validation);
        if !spec_path.exists() {
            std::fs::write(&spec_path, &initial_prompt)
                .map_err(|e| stage_fail(Stage::Execution, e.to_string(), &ws))?;
        }

        let max_attempts = config.executor.max_attempts.max(1);
        let mut attempts_used = task.attempts_used;
        let mut session_id = task.session_id.clone();
        let mut latest_validation_json = task.validation_json.clone();
        let mut latest_output_tail = task.executor_output_tail.clone();
        let mut latest_report: Option<ValidationReport> = latest_validation_json
            .as_deref()
            .and_then(ValidationReport::from_json);

        if attempts_used >= max_attempts {
            let detail = format!(
                "attempt budget already exhausted ({attempts_used}/{max_attempts})"
            );
            return Err(stage_fail_with(
                FailureOutcome::Exhausted,
                Stage::Validation,
                detail,
                &ws,
                latest_validation_json.clone(),
                latest_output_tail.clone(),
            ));
        }

        loop {
            if self.task_stopped(&task.id).await? {
                return Ok(());
            }
            let attempt = attempts_used + 1;
            let started_at = now_iso();
            let is_persistent = config.executor.session.is_persistent();

            let prompt = if attempt == 1 {
                initial_prompt.clone()
            } else {
                let report = latest_report.clone().unwrap_or_else(|| fallback_repair_report(task));
                build_repair_prompt(
                    &task.specification,
                    &report,
                    attempt,
                    max_attempts,
                    is_persistent,
                    has_validation,
                )
            };

            reporter.set_attempt(attempt);
            reporter
                .emit(
                    LogKind::AttemptStarted,
                    None,
                    serde_json::json!({
                        "attempt": attempt,
                        "max_attempts": max_attempts,
                    }),
                )
                .await?;
            self.store
                .record_event(
                    &task.id,
                    "attempt_started",
                    &format!("attempt {attempt}/{max_attempts}"),
                )
                .await?;

            let head_before = match self.git.rev_parse(&ws.worktree, "HEAD").await {
                Ok(rev) => rev,
                Err(e) => {
                    let detail =
                        format!("failed to record worktree HEAD before execution: {e}");
                    self.persist_attempt(
                        task,
                        reporter,
                        attempt,
                        max_attempts,
                        started_at.clone(),
                        None,
                        None,
                        None,
                        None,
                        session_id.clone(),
                        "ERROR",
                        Some(detail.clone()),
                    )
                    .await?;
                    return Err(stage_fail_full(
                        FailureOutcome::Error,
                        Stage::ChangeVerification,
                        detail,
                        &ws,
                        latest_validation_json.clone(),
                        latest_output_tail.clone(),
                    ));
                }
            };

            let request = ExecutionRequest {
                task_id: task.id.clone(),
                worktree: ws.worktree.clone(),
                specification: prompt,
                spec_path: spec_path.clone(),
                config: config.clone(),
                attempt,
                max_attempts,
                session: SessionRequest {
                    mode: config.executor.session.mode,
                    session_dir: ws.session_dir(),
                    session_id: session_id.clone(),
                },
            };

            let outcome = match self.executor.execute_logged(request, Some(reporter.clone())).await {
                Ok(outcome) => outcome,
                Err(e) => {
                    let (stage, detail) = classify_executor_error(&e);
                    self.persist_attempt(
                        task,
                        reporter,
                        attempt,
                        max_attempts,
                        started_at.clone(),
                        None,
                        None,
                        None,
                        None,
                        session_id.clone(),
                        "ERROR",
                        Some(detail.clone()),
                    )
                    .await?;
                    return Err(stage_fail_full(
                        FailureOutcome::Error,
                        stage,
                        detail,
                        &ws,
                        latest_validation_json.clone(),
                        latest_output_tail.clone(),
                    ));
                }
            };

            let evidence_tail = (!outcome.output.is_empty()).then(|| outcome.output.clone());
            if let Some(found) = &outcome.session_id {
                session_id = Some(found.clone());
            }
            self.store
                .record_event(
                    &task.id,
                    "executor_finished",
                    &format!(
                        "attempt={} success={} timed_out={} permission_denied={} exit={:?}",
                        attempt,
                        outcome.success,
                        outcome.timed_out,
                        outcome.permission_denied,
                        outcome.exit_code
                    ),
                )
                .await?;

            if self.task_stopped(&task.id).await? {
                return Ok(());
            }

            // Verify Git safety on every attempt: executors only edit the
            // working tree and must never move HEAD or change branches.
            let head_after = match self.git.rev_parse(&ws.worktree, "HEAD").await {
                Ok(rev) => rev,
                Err(e) => {
                    let detail =
                        format!("failed to record worktree HEAD after execution: {e}");
                    self.persist_attempt_outcome(
                        task,
                        reporter,
                        &ws,
                        attempt,
                        max_attempts,
                        &started_at,
                        Some(&outcome),
                        evidence_tail.clone(),
                        None,
                        None,
                        session_id.clone(),
                        "ERROR",
                        Some(detail.clone()),
                    )
                    .await?;
                    return Err(stage_fail_full(
                        FailureOutcome::Error,
                        Stage::ChangeVerification,
                        detail,
                        &ws,
                        latest_validation_json.clone(),
                        evidence_tail,
                    ));
                }
            };
            let branch_after = match self.git.current_branch(&ws.worktree).await {
                Ok(branch) => branch,
                Err(e) => {
                    let detail = format!("failed to verify worktree branch: {e}");
                    self.persist_attempt_outcome(
                        task,
                        reporter,
                        &ws,
                        attempt,
                        max_attempts,
                        &started_at,
                        Some(&outcome),
                        evidence_tail.clone(),
                        None,
                        None,
                        session_id.clone(),
                        "ERROR",
                        Some(detail.clone()),
                    )
                    .await?;
                    return Err(stage_fail_full(
                        FailureOutcome::Error,
                        Stage::ChangeVerification,
                        detail,
                        &ws,
                        latest_validation_json.clone(),
                        evidence_tail,
                    ));
                }
            };
            if head_after != head_before || branch_after != ws.branch {
                let detail = format!(
                    "Executor modified Git history: HEAD {head_before} -> {head_after}, branch '{}' -> '{}'",
                    ws.branch, branch_after
                );
                self.persist_attempt_outcome(
                    task,
                    reporter,
                    &ws,
                    attempt,
                    max_attempts,
                    &started_at,
                    Some(&outcome),
                    evidence_tail.clone(),
                    None,
                    None,
                    session_id.clone(),
                    "ERROR",
                    Some(detail.clone()),
                )
                .await?;
                return Err(stage_fail_full(
                    FailureOutcome::Error,
                    Stage::ChangeVerification,
                    detail,
                    &ws,
                    latest_validation_json.clone(),
                    evidence_tail,
                ));
            }

            if outcome.timed_out {
                let detail = format!(
                    "executor exceeded {}s and was terminated",
                    config.executor.timeout_seconds
                );
                self.persist_attempt_outcome(
                    task,
                    reporter,
                    &ws,
                    attempt,
                    max_attempts,
                    &started_at,
                    Some(&outcome),
                    evidence_tail.clone(),
                    None,
                    None,
                    session_id.clone(),
                    "ERROR",
                    Some(detail.clone()),
                )
                .await?;
                return Err(stage_fail_full(
                    FailureOutcome::Error,
                    Stage::ExecutionTimeout,
                    detail,
                    &ws,
                    latest_validation_json.clone(),
                    evidence_tail,
                ));
            }
            if outcome.permission_denied {
                let detail = "executor attempted a non-permitted operation".to_string();
                self.persist_attempt_outcome(
                    task,
                    reporter,
                    &ws,
                    attempt,
                    max_attempts,
                    &started_at,
                    Some(&outcome),
                    evidence_tail.clone(),
                    None,
                    None,
                    session_id.clone(),
                    "ERROR",
                    Some(detail.clone()),
                )
                .await?;
                return Err(stage_fail_full(
                    FailureOutcome::Error,
                    Stage::PermissionEnforcement,
                    detail,
                    &ws,
                    latest_validation_json.clone(),
                    evidence_tail,
                ));
            }
            if !outcome.success {
                let detail = format!("executor exited with code {:?}", outcome.exit_code);
                self.persist_attempt_outcome(
                    task,
                    reporter,
                    &ws,
                    attempt,
                    max_attempts,
                    &started_at,
                    Some(&outcome),
                    evidence_tail.clone(),
                    None,
                    None,
                    session_id.clone(),
                    "ERROR",
                    Some(detail.clone()),
                )
                .await?;
                return Err(stage_fail_full(
                    FailureOutcome::Error,
                    Stage::Execution,
                    detail,
                    &ws,
                    latest_validation_json.clone(),
                    evidence_tail,
                ));
            }

            // Verify that the attempt produced an implementation.
            let changed = match self.git.has_changes(&ws.worktree).await {
                Ok(changed) => changed,
                Err(e) => {
                    let detail = format!("failed to verify implementation changes: {e}");
                    self.persist_attempt_outcome(
                        task,
                        reporter,
                        &ws,
                        attempt,
                        max_attempts,
                        &started_at,
                        Some(&outcome),
                        evidence_tail.clone(),
                        None,
                        None,
                        session_id.clone(),
                        "ERROR",
                        Some(detail.clone()),
                    )
                    .await?;
                    return Err(stage_fail_full(
                        FailureOutcome::Error,
                        Stage::ChangeVerification,
                        detail,
                        &ws,
                        latest_validation_json.clone(),
                        evidence_tail,
                    ));
                }
            };
            if !changed {
                let detail = "executor produced no implementation changes".to_string();
                self.persist_attempt_outcome(
                    task,
                    reporter,
                    &ws,
                    attempt,
                    max_attempts,
                    &started_at,
                    Some(&outcome),
                    evidence_tail.clone(),
                    None,
                    None,
                    session_id.clone(),
                    "ERROR",
                    Some(detail.clone()),
                )
                .await?;
                return Err(stage_fail_full(
                    FailureOutcome::Error,
                    Stage::ChangeVerification,
                    detail,
                    &ws,
                    latest_validation_json.clone(),
                    evidence_tail,
                ));
            }

            if self.task_stopped(&task.id).await? {
                return Ok(());
            }

            // --- Independent validation (or intentional skip) ---
            if !has_validation {
                let report = ValidationReport::skipped();
                let report_json = serde_json::to_string(&report).ok();
                self.store
                    .record_event(&task.id, "validation_skipped", "no validation commands configured")
                    .await?;
                if self.task_stopped(&task.id).await? {
                    return Ok(());
                }
                return self
                    .commit_and_finish(
                        task,
                        reporter,
                        &ws,
                        repo,
                        &started_at,
                        attempt,
                        max_attempts,
                        Some(&outcome),
                        evidence_tail,
                        report_json,
                        Some("SKIPPED"),
                        session_id,
                    )
                    .await;
            }

            self.store
                .set_validating(&task.id)
                .await
                .map_err(|e| stage_setup(Stage::Validation, e.to_string()))?;
            let report = match run_validation_with_log(
                &ws.worktree,
                &config.validation,
                Some(reporter),
                config.logging.validation,
            )
            .await
            {
                Ok(report) => report,
                Err(e) => {
                    let detail = format!("validation infrastructure error: {e}");
                    self.persist_attempt_outcome(
                        task,
                        reporter,
                        &ws,
                        attempt,
                        max_attempts,
                        &started_at,
                        Some(&outcome),
                        evidence_tail.clone(),
                        None,
                        None,
                        session_id.clone(),
                        "ERROR",
                        Some(detail.clone()),
                    )
                    .await?;
                    return Err(stage_fail_full(
                        FailureOutcome::Error,
                        Stage::Validation,
                        detail,
                        &ws,
                        latest_validation_json.clone(),
                        evidence_tail,
                    ));
                }
            };
            let validation_json = serde_json::to_string(&report).ok();
            latest_validation_json = validation_json.clone();
            latest_output_tail = evidence_tail.clone();
            latest_report = Some(report.clone());
            let verdict_str = report.verdict_str().to_string();

            match (report.skipped, report.verdict) {
                (_, Some(ValidationVerdict::Pass)) => {
                    if self.task_stopped(&task.id).await? {
                        return Ok(());
                    }
                    return self
                        .commit_and_finish(
                            task,
                            reporter,
                            &ws,
                            repo,
                            &started_at,
                            attempt,
                            max_attempts,
                            Some(&outcome),
                            evidence_tail,
                            validation_json,
                            Some(&verdict_str),
                            session_id,
                        )
                        .await;
                }
                (_, Some(ValidationVerdict::Fail)) => {
                    let detail = validation_failure_summary(&report);
                    if attempt >= max_attempts {
                        self.persist_attempt_outcome(
                            task,
                            reporter,
                            &ws,
                            attempt,
                            max_attempts,
                            &started_at,
                            Some(&outcome),
                            evidence_tail.clone(),
                            validation_json.clone(),
                            Some(&verdict_str),
                            session_id.clone(),
                            "EXHAUSTED",
                            Some(detail.clone()),
                        )
                        .await?;
                        return Err(stage_fail_with(
                            FailureOutcome::Exhausted,
                            Stage::Validation,
                            format!(
                                "{detail} (attempt {attempt}/{max_attempts} reached; no automatic repair remains)"
                            ),
                            &ws,
                            validation_json,
                            evidence_tail,
                        ));
                    }
                    self.persist_attempt_outcome(
                        task,
                        reporter,
                        &ws,
                        attempt,
                        max_attempts,
                        &started_at,
                        Some(&outcome),
                        evidence_tail.clone(),
                        validation_json.clone(),
                        Some(&verdict_str),
                        session_id.clone(),
                        "FAILED",
                        Some(detail.clone()),
                    )
                    .await?;
                    let still_active = self
                        .store
                        .set_running_for_repair(
                            &task.id,
                            &format!(
                                "validation FAIL on attempt {attempt}/{max_attempts}; starting repair"
                            ),
                        )
                        .await?;
                    if !still_active {
                        return Ok(());
                    }
                    attempts_used = attempt;
                    continue;
                }
                (_, Some(ValidationVerdict::Error)) => {
                    let detail = validation_error_summary(&report);
                    self.persist_attempt_outcome(
                        task,
                        reporter,
                        &ws,
                        attempt,
                        max_attempts,
                        &started_at,
                        Some(&outcome),
                        evidence_tail.clone(),
                        validation_json.clone(),
                        Some(&verdict_str),
                        session_id.clone(),
                        "ERROR",
                        Some(detail.clone()),
                    )
                    .await?;
                    return Err(stage_fail_full(
                        FailureOutcome::Error,
                        Stage::Validation,
                        detail,
                        &ws,
                        validation_json,
                        evidence_tail,
                    ));
                }
                _ => unreachable!("non-skipped validation has a verdict"),
            }
        }
    }

    async fn task_stopped(&self, id: &str) -> Result<bool> {
        match self.store.get_task(id).await? {
            None => Ok(true),
            Some(current) => Ok(matches!(
                current.state,
                TaskState::Paused | TaskState::Discarding | TaskState::Terminal
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn persist_attempt(
        &self,
        task: &TaskRecord,
        reporter: &Arc<LogReporter>,
        attempt: u32,
        max_attempts: u32,
        started_at: String,
        outcome: Option<&ExecutionOutcome>,
        output_tail: Option<String>,
        validation_json: Option<String>,
        validation_verdict: Option<&str>,
        session_id: Option<String>,
        attempt_outcome: &str,
        error_detail: Option<String>,
    ) -> Result<()> {
        reporter
            .emit(
                LogKind::AttemptFinished,
                None,
                serde_json::json!({
                    "attempt": attempt,
                    "outcome": attempt_outcome,
                    "validation_verdict": validation_verdict,
                    "error": &error_detail,
                }),
            )
            .await?;
        self.store
            .record_attempt(&NewAttempt {
                task_id: task.id.clone(),
                attempt_number: attempt,
                max_attempts,
                started_at,
                finished_at: now_iso(),
                executor_success: outcome.map(|o| o.success),
                exit_code: outcome.and_then(|o| o.exit_code),
                timed_out: outcome.map(|o| o.timed_out).unwrap_or(false),
                permission_denied: outcome.map(|o| o.permission_denied).unwrap_or(false),
                output_tail,
                validation_verdict: validation_verdict.map(str::to_string),
                validation_json,
                session_id,
                outcome: attempt_outcome.to_string(),
                error_detail,
            })
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn persist_attempt_outcome(
        &self,
        task: &TaskRecord,
        reporter: &Arc<LogReporter>,
        ws: &TaskWorkspace,
        attempt: u32,
        max_attempts: u32,
        started_at: &str,
        outcome: Option<&ExecutionOutcome>,
        output_tail: Option<String>,
        validation_json: Option<String>,
        validation_verdict: Option<&str>,
        session_id: Option<String>,
        attempt_outcome: &str,
        error_detail: Option<String>,
    ) -> std::result::Result<(), PipelineFailure> {
        let _ = ws;
        self.persist_attempt(
            task,
            reporter,
            attempt,
            max_attempts,
            started_at.to_string(),
            outcome,
            output_tail,
            validation_json,
            validation_verdict,
            session_id,
            attempt_outcome,
            error_detail,
        )
        .await
        .map_err(|e| PipelineFailure::Setup {
            stage: Stage::Execution,
            detail: e.to_string(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_and_finish(
        &self,
        task: &TaskRecord,
        reporter: &Arc<LogReporter>,
        ws: &TaskWorkspace,
        repo: &Path,
        started_at: &str,
        attempt: u32,
        max_attempts: u32,
        outcome: Option<&ExecutionOutcome>,
        evidence_tail: Option<String>,
        validation_json: Option<String>,
        validation_verdict: Option<&str>,
        session_id: Option<String>,
    ) -> std::result::Result<(), PipelineFailure> {
        let message = format!("factory({}): {}", task.id, task.title);
        let commit = match self.git.commit_all(&ws.worktree, &message).await {
            Ok(commit) => commit,
            Err(e) => {
                let detail = e.to_string();
                self.persist_attempt_outcome(
                    task,
                    reporter,
                    ws,
                    attempt,
                    max_attempts,
                    started_at,
                    outcome,
                    evidence_tail.clone(),
                    validation_json.clone(),
                    validation_verdict,
                    session_id,
                    "ERROR",
                    Some(format!("commit creation failed: {detail}")),
                )
                .await?;
                return Err(stage_fail_full(
                    FailureOutcome::Error,
                    Stage::CommitCreation,
                    detail,
                    ws,
                    validation_json,
                    evidence_tail,
                ));
            }
        };
        self.persist_attempt_outcome(
            task,
            reporter,
            ws,
            attempt,
            max_attempts,
            started_at,
            outcome,
            evidence_tail.clone(),
            validation_json.clone(),
            validation_verdict,
            session_id,
            "SUCCEEDED",
            None,
        )
        .await?;

        if let Err(e) = self.git.remove_worktree(repo, &ws.worktree).await {
            tracing::warn!("worktree removal failed for {}: {e}", task.id);
            self.store
                .record_event(&task.id, "worktree_removal_failed", &e.to_string())
                .await
                .map_err(|e| PipelineFailure::Setup {
                    stage: Stage::WorkspaceCreation,
                    detail: e.to_string(),
                })?;
        }
        let evidence = TaskEvidence {
            branch: Some(ws.branch.clone()),
            commit: Some(commit.clone()),
            workspace_path: Some(ws.dir.display().to_string()),
            validation_json,
            executor_output_tail: evidence_tail,
        };
        reporter
            .emit(
                LogKind::TaskFinished,
                None,
                serde_json::json!({
                    "outcome": "SUCCEEDED",
                    "state": "completed",
                    "branch": &ws.branch,
                    "commit": &commit,
                }),
            )
            .await
            .map_err(|e| PipelineFailure::Setup {
                stage: Stage::Execution,
                detail: format!("task log persistence failed: {e}"),
            })?;
        reporter.finish().await.map_err(|e| PipelineFailure::Setup {
            stage: Stage::Execution,
            detail: format!("task log persistence failed: {e}"),
        })?;
        self.store
            .finish(
                &task.id,
                TaskState::Completed,
                Some("SUCCEEDED"),
                None,
                Some(&evidence),
            )
            .await?;
        self.store
            .record_event(
                &task.id,
                "delivered",
                &format!("branch {} commit {}", ws.branch, commit),
            )
            .await?;
        tracing::info!(
            "task {} SUCCEEDED on branch {} ({})",
            task.id,
            ws.branch,
            commit
        );
        Ok(())
    }
}

fn classify_executor_error(e: &FactoryError) -> (Stage, String) {
    match e {
        FactoryError::ExecutorStartup { .. } | FactoryError::Secret(_) => {
            (Stage::ExecutorStartup, e.to_string())
        }
        FactoryError::SandboxUnavailable { .. } | FactoryError::UnsupportedOperation { .. } => {
            (Stage::PermissionEnforcement, e.to_string())
        }
        FactoryError::Session(_) => (Stage::Session, e.to_string()),
        _ => (Stage::Execution, e.to_string()),
    }
}

fn fallback_repair_report(task: &TaskRecord) -> ValidationReport {
    let detail = task
        .failure_detail
        .clone()
        .unwrap_or_else(|| "previous attempt failed validation".to_string());
    ValidationReport {
        skipped: false,
        verdict: Some(ValidationVerdict::Fail),
        passed: false,
        results: Vec::new(),
        failure: Some(FailureReport {
            failed_commands: Vec::new(),
            failed_tests: Vec::new(),
            expected: Vec::new(),
            actual: Vec::new(),
            diagnostics: detail,
        }),
    }
}

fn validation_failure_summary(report: &ValidationReport) -> String {
    let commands: Vec<String> = report
        .failure
        .as_ref()
        .map(|f| f.failed_commands.clone())
        .unwrap_or_default();
    if commands.is_empty() {
        "validation failed".to_string()
    } else {
        format!("validation failed: {}", commands.join(", "))
    }
}

fn validation_error_summary(report: &ValidationReport) -> String {
    let diagnostics: Vec<String> = report
        .results
        .iter()
        .filter(|r| r.verdict == ValidationVerdict::Error)
        .map(|r| {
            r.diagnostic
                .clone()
                .unwrap_or_else(|| format!("'{}'", r.command))
        })
        .collect();
    if diagnostics.is_empty() {
        "validation error: reliable validation verdict unavailable".to_string()
    } else {
        format!("validation error: {}", diagnostics.join("; "))
    }
}

enum PipelineFailure {
    Stage {
        stage: Stage,
        detail: String,
        evidence: Option<TaskEvidence>,
        outcome: FailureOutcome,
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

fn stage_setup(stage: Stage, detail: String) -> PipelineFailure {
    PipelineFailure::Setup { stage, detail }
}

fn stage_fail(stage: Stage, detail: String, ws: &TaskWorkspace) -> PipelineFailure {
    stage_fail_full(FailureOutcome::Error, stage, detail, ws, None, None)
}

fn stage_fail_full(
    outcome: FailureOutcome,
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
        outcome,
    }
}

fn stage_fail_with(
    outcome: FailureOutcome,
    stage: Stage,
    detail: String,
    ws: &TaskWorkspace,
    validation_json: Option<String>,
    output_tail: Option<String>,
) -> PipelineFailure {
    stage_fail_full(outcome, stage, detail, ws, validation_json, output_tail)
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


