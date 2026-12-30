use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::advisor::{
    self, ParsedReview, ReviewMode, ReviewPromptInput,
};
use crate::config::{
    AdvisorResolution, ExecutorCatalog, ExecutorSection, ProjectConfig, ResolvedExecutor,
};
use crate::error::{FactoryError, Result};
use crate::executor::{
    advisory_repair_finding_instructions, build_advisory_repair_prompt, build_executor_prompt,
    build_follow_up_prompt, build_repair_prompt, AdvisorRequest, ExecutionOutcome,
    ExecutionRequest, Executor, SessionRequest,
};
use crate::git::Git;
use crate::log_event::{LogKind, LogRole};
use crate::log_reporter::LogReporter;
use crate::storage::{
    now_iso, AdvisorDecision, AdvisorFinding, AdvisorReviewCompletion, FinalizationOutcome,
    NewAdvisorDecision, NewAdvisorFinding, NewAdvisorReviewStart, NewAttempt, Store,
    TaskEvidence, TaskRecord,
};
use crate::task::{Stage, TaskState};
use crate::task_lock::TaskLock;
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
        let branch = crate::task::task_branch_name(task_id, title);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkspacePathKind {
    Missing,
    Directory,
    Symlink,
    Other,
}

fn inspect_workspace_path(path: &Path) -> std::result::Result<WorkspacePathKind, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Ok(WorkspacePathKind::Symlink),
        Ok(meta) if meta.is_dir() => Ok(WorkspacePathKind::Directory),
        Ok(_) => Ok(WorkspacePathKind::Other),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(WorkspacePathKind::Missing),
        Err(e) => Err(format!("cannot inspect {}: {e}", path.display())),
    }
}

fn is_directory_empty(path: &Path) -> std::result::Result<bool, String> {
    let mut entries = std::fs::read_dir(path)
        .map_err(|e| format!("cannot read directory {}: {e}", path.display()))?;
    match entries.next() {
        None => Ok(true),
        Some(Ok(_)) => Ok(false),
        Some(Err(e)) => Err(format!("cannot read directory {}: {e}", path.display())),
    }
}

#[derive(Debug, Clone, Copy)]
enum FailureOutcome {
    Exhausted,
    Error,
}

enum ReviewStep {
    Finalize {
        expected_candidate: Option<String>,
        warnings: Vec<String>,
    },
    Repair {
        run_id: i64,
        round_number: u32,
        findings: Vec<AdvisorFinding>,
        validation_report: Option<ValidationReport>,
    },
    Stopped,
}

/// Blocking findings and run identity carried into the next repair attempt.
struct PendingAdvisoryRepair {
    run_id: i64,
    round_number: u32,
    findings: Vec<AdvisorFinding>,
    validation_report: Option<ValidationReport>,
}

enum ReviewAttemptResult {
    Valid {
        parsed: ParsedReview,
        response_json: String,
    },
    Error {
        kind: String,
        detail: String,
        response_json: Option<String>,
    },
}

fn classify_advisory_error(e: &FactoryError) -> &'static str {
    match e {
        FactoryError::SandboxUnavailable { .. } | FactoryError::UnsupportedOperation { .. } => {
            "isolation_failure"
        }
        _ => "process_failure",
    }
}

fn cap_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push_str("\n…[truncated]\n");
        out
    }
}

fn next_finding_index(findings: &[AdvisorFinding]) -> u32 {
    findings
        .iter()
        .filter_map(|finding| {
            finding
                .finding_key
                .trim_start_matches('F')
                .parse::<u32>()
                .ok()
        })
        .max()
        .unwrap_or(0)
        + 1
}

fn unresolved_warning_lines(
    findings: &[AdvisorFinding],
    decisions: &[AdvisorDecision],
) -> Vec<String> {
    findings
        .iter()
        .filter(|finding| finding.status == "open")
        .map(|finding| {
            let reason = decisions
                .iter()
                .rev()
                .find(|decision| decision.finding_key == finding.finding_key)
                .map(|decision| decision.reason.clone())
                .unwrap_or_else(|| {
                    format!(
                        "unresolved {} blocker from round {}",
                        finding.origin, finding.discovered_round
                    )
                });
            format!(
                "{}: {} — {}",
                finding.finding_key, finding.statement, reason
            )
        })
        .collect()
}

fn project_rules_text(project_config_path: &Path, project_config_text: &str) -> String {
    let mut out = String::new();
    out.push_str("Project configuration (`.factory/config.toml`):\n```toml\n");
    out.push_str(project_config_text.trim_end());
    out.push_str("\n```\n");
    if let Some(repo) = project_config_path.parent().and_then(|p| p.parent()) {
        for name in ["AGENTS.md", "CLAUDE.md", ".factory/rules.md"] {
            let path = repo.join(name);
            if let Ok(text) = std::fs::read_to_string(&path) {
                out.push_str(&format!(
                    "\nProject rule file `{name}`:\n```\n{}\n```\n",
                    text.trim_end()
                ));
            }
        }
    }
    out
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
        let reporter =
            LogReporter::start_owned(self.store.clone(), &task.id, task.claim_generation).await?;
        let run_number = self.store.advisor_run_number(&task.id).await?;
        reporter.set_scope(Some(LogRole::Executor), Some(run_number), None);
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
                let _lock = TaskLock::acquire(&task.id).await?;
                if self.task_stopped(&task).await? {
                    let _ = reporter.finish().await;
                    return Ok(());
                }
                let detail = self
                    .finalize_failure_log(&task.id, &reporter, outcome.as_str(), stage, &detail)
                    .await;
                tracing::warn!(
                    "task {} ended {} at {}: {detail}",
                    task.id,
                    outcome.as_str(),
                    stage.as_str()
                );
                let finalized = self
                    .store
                    .finish_owned(
                        &task.id,
                        task.claim_generation,
                        TaskState::Failed,
                        Some(outcome.as_str()),
                        Some((stage, &detail)),
                        evidence.as_ref(),
                    )
                    .await?;
                if finalized == FinalizationOutcome::Rejected {
                    tracing::info!(
                        "task {} failure finalization rejected; no evidence or notification recorded",
                        task.id
                    );
                }
                Ok(())
            }
            Err(PipelineFailure::Setup { stage, detail }) => {
                let _lock = TaskLock::acquire(&task.id).await?;
                if self.task_stopped(&task).await? {
                    let _ = reporter.finish().await;
                    return Ok(());
                }
                let detail = self
                    .finalize_failure_log(&task.id, &reporter, "ERROR", stage, &detail)
                    .await;
                tracing::warn!("task {} error at {}: {detail}", task.id, stage.as_str());
                let finalized = self
                    .store
                    .finish_owned(
                        &task.id,
                        task.claim_generation,
                        TaskState::Failed,
                        Some("ERROR"),
                        Some((stage, &detail)),
                        None,
                    )
                    .await?;
                if finalized == FinalizationOutcome::Rejected {
                    tracing::info!(
                        "task {} error finalization rejected; no evidence or notification recorded",
                        task.id
                    );
                }
                Ok(())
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

    /// Free `branch` from other registered worktrees (failed or skipped
    /// chain tasks) without touching their working files, so the current
    /// chain task can check out the shared branch. Never deletes a branch.
    async fn detach_branch_holders(
        &self,
        repo: &Path,
        branch: &str,
        keep: &Path,
        lock: &TaskLock,
    ) -> Result<Vec<PathBuf>> {
        let holders = self.git.worktrees_on_branch(repo, branch).await?;
        let keep_canonical = keep.canonicalize().ok();
        let mut detached = Vec::new();
        for path in holders {
            let same = path == keep
                || (keep_canonical.is_some() && path.canonicalize().ok() == keep_canonical);
            if same {
                continue;
            }
            if path.exists() {
                self.git.detach_worktree(&path, lock).await?;
            } else {
                self.git.prune_worktrees(repo, lock).await?;
            }
            detached.push(path);
        }
        Ok(detached)
    }

    /// Build a fresh-context preamble for a follow-up task with references
    /// to its chain ancestors and their completion results.
    async fn preceding_context(&self, task: &TaskRecord) -> Result<Option<String>> {
        let mut ancestors = Vec::new();
        let mut seen = std::collections::HashSet::new();
        seen.insert(task.id.clone());
        let mut cursor = task.depends_on.clone();
        while let Some(pred_id) = cursor {
            if !seen.insert(pred_id.clone()) {
                return Err(FactoryError::user(format!(
                    "cyclic dependency chain detected at task '{pred_id}'"
                )));
            }
            let pred = self.store.get_task(&pred_id).await?.ok_or_else(|| {
                FactoryError::user(format!(
                    "dependency chain is inconsistent: missing predecessor '{pred_id}'"
                ))
            })?;
            cursor = pred.depends_on.clone();
            ancestors.push(pred);
        }
        if ancestors.is_empty() {
            return Ok(None);
        }
        ancestors.reverse();
        let mut out = String::from("# Preceding task context\n\n");
        out.push_str(&format!(
            "This follow-up starts in a fresh agent context on branch `{}`. It continues from \
             the latest commit on that branch; inspect the existing working tree and Git history \
             for prior changes.\n\n",
            task.branch.as_deref().unwrap_or("(inherited branch)")
        ));
        out.push_str("## Preceding tasks in this chain\n");
        for pred in ancestors {
            let state = crate::storage::display_state(&pred);
            out.push_str(&format!(
                "\n- **{}** — \"{}\": {}{}",
                pred.id,
                pred.title,
                state,
                pred.outcome
                    .as_deref()
                    .map(|o| format!(" ({o})"))
                    .unwrap_or_default()
            ));
            out.push('\n');
            if let Some(branch) = pred.branch.as_deref() {
                out.push_str(&format!("  - branch: `{branch}`\n"));
            }
            if let Some(commit) = pred.commit.as_deref() {
                out.push_str(&format!("  - commit: `{commit}`\n"));
            }
            let verdict = pred
                .validation_json
                .as_deref()
                .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok())
                .and_then(|v| {
                    v.get("verdict")
                        .and_then(|x| x.as_str())
                        .map(str::to_string)
                        .or_else(|| {
                            v.get("skipped")
                                .and_then(|s| s.as_bool())
                                .filter(|s| *s)
                                .map(|_| "SKIPPED".to_string())
                        })
                });
            if let Some(verdict) = verdict {
                out.push_str(&format!("  - validation: {verdict}\n"));
            }
            if let Some(detail) = pred
                .failure_detail
                .as_deref()
                .or(pred.executor_output_tail.as_deref())
            {
                let summary: String = detail.chars().take(400).collect();
                let summary = summary.replace('\n', " ");
                if !summary.trim().is_empty() {
                    out.push_str(&format!("  - result: {}\n", summary.trim()));
                }
            }
        }
        Ok(Some(out))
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
        let repo = Path::new(&project.repo_path);
        let project_config_path = ProjectConfig::config_path(repo);
        let machine_config_path = match self.store.machine_config_path() {
            Some(path) => path.to_path_buf(),
            None => crate::paths::machine_config_path().map_err(|e| {
                setup(Stage::ExecutorStartup, e.to_string())
            })?,
        };
        let mut config = ProjectConfig::load(repo).map_err(|e| {
            setup(
                Stage::WorkspaceCreation,
                format!("invalid configuration: {e}"),
            )
        })?;
        let machine = self
            .store
            .load_machine_config()
            .map_err(|e| setup(Stage::ExecutorStartup, format!("invalid machine configuration: {e}")))?;
        let catalog = ExecutorCatalog::new(&config, &machine)
            .map_err(|e| setup(Stage::ExecutorStartup, e.to_string()))?;
        let advisor_resolution = crate::config::resolve_advisor(&config, &machine, &catalog)
            .map_err(|e| {
                setup(
                    Stage::Advisory,
                    format!("invalid advisor configuration: {e}"),
                )
            })?;
        let project_config_text = std::fs::read_to_string(&project_config_path).unwrap_or_default();
        let (resolved, historical_unassigned) = match task.executor_alias.as_deref() {
            Some(alias) => (
                catalog.resolve(Some(alias)).map_err(|e| {
                    setup(
                        Stage::ExecutorStartup,
                        format!("assigned executor '{alias}' is unavailable: {e}"),
                    )
                })?,
                false,
            ),
            None => (
                catalog.resolve_legacy().map_err(|e| {
                    setup(
                        Stage::ExecutorStartup,
                        format!("task {} cannot run: {e}", task.id),
                    )
                })?,
                true,
            ),
        };
        if historical_unassigned {
            let persisted = self
                .store
                .set_executor_alias_owned(&task.id, task.claim_generation, &resolved.alias)
                .await
                .map_err(|e| setup(Stage::ExecutorStartup, e.to_string()))?;
            if !persisted {
                return Ok(());
            }
        }
        let session_fingerprint = session_backend_fingerprint(&resolved.executor);
        if resolved.executor.session.is_persistent() && task.session_id.is_some() {
            let events = self
                .store
                .task_events(&task.id)
                .await
                .map_err(|e| setup(Stage::Session, e.to_string()))?;
            if let Some(recorded) = latest_session_backend(&events) {
                if recorded != session_fingerprint {
                    return Err(setup(
                        Stage::Session,
                        format!(
                            "cannot resume persistent session for task {} with executor alias '{}': the recorded session belongs to incompatible executor settings; retry the task to reset the session or restore compatible settings",
                            task.id, resolved.alias
                        ),
                    ));
                }
            }
        }
        let executor = resolved.executor.clone();
        config.executor = Some(executor.clone());
        let _ = self
            .store
            .record_event_owned(
                &task.id,
                task.claim_generation,
                "executor_selected",
                &format!(
                    "alias={} source={}",
                    resolved.alias,
                    resolved.source.as_str()
                ),
            )
            .await;

        let mut ws = TaskWorkspace::new(&project.id, &task.id, &task.title)
            .map_err(|e| setup(Stage::WorkspaceCreation, e.to_string()))?;


        // Workspace recovery shared by resume, retry, and repair attempts.
        // Serialized with owner lifecycle handoffs and stale execution
        // cleanup through the per-task lock, which also waits for any live
        // Git mutation process tree left by a dead worker; never removes
        // ambiguous, unregistered, wrong-branch or unreadable workspaces.
        let prep_lock = TaskLock::acquire(&task.id)
            .await
            .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
        if self.task_stopped(task).await? {
            return Ok(());
        }
        if let Some(branch) = task.branch.as_deref() {
            ws.branch = branch.to_string();
        } else if task.branch_inherited {
            return Err(stage_fail(
                Stage::WorkspaceCreation,
                "follow-up task has no recorded inherited branch; refusing to derive or switch branches"
                    .to_string(),
                &ws,
            ));
        }
        if let Some(project_dir) = ws.dir.parent() {
            match inspect_workspace_path(project_dir)
                .map_err(|e| stage_fail(Stage::WorkspaceCreation, e, &ws))?
            {
                WorkspacePathKind::Missing | WorkspacePathKind::Directory => {}
                WorkspacePathKind::Symlink => {
                    return Err(stage_fail(
                        Stage::WorkspaceCreation,
                        format!(
                            "unexpected symlink at project workspace root {}; preserving all contents and refusing recovery",
                            project_dir.display()
                        ),
                        &ws,
                    ));
                }
                WorkspacePathKind::Other => {
                    return Err(stage_fail(
                        Stage::WorkspaceCreation,
                        format!(
                            "project workspace root {} is not a directory; preserving all contents and refusing recovery",
                            project_dir.display()
                        ),
                        &ws,
                    ));
                }
            }
        }
        match inspect_workspace_path(&ws.dir)
            .map_err(|e| stage_fail(Stage::WorkspaceCreation, e, &ws))?
        {
            WorkspacePathKind::Missing | WorkspacePathKind::Directory => {}
            WorkspacePathKind::Symlink => {
                return Err(stage_fail(
                    Stage::WorkspaceCreation,
                    format!(
                        "unexpected symlink at task workspace {}; preserving all contents and refusing recovery",
                        ws.dir.display()
                    ),
                    &ws,
                ));
            }
            WorkspacePathKind::Other => {
                return Err(stage_fail(
                    Stage::WorkspaceCreation,
                    format!(
                        "task workspace {} is not a directory; preserving all contents and refusing recovery",
                        ws.dir.display()
                    ),
                    &ws,
                ));
            }
        }
        let worktree_kind = inspect_workspace_path(&ws.worktree)
            .map_err(|e| stage_fail(Stage::WorkspaceCreation, e, &ws))?;
        match worktree_kind {
            WorkspacePathKind::Missing | WorkspacePathKind::Directory => {}
            WorkspacePathKind::Symlink => {
                return Err(stage_fail(
                    Stage::WorkspaceCreation,
                    format!(
                        "unexpected symlink at workspace {}; preserving all contents and refusing recovery",
                        ws.worktree.display()
                    ),
                    &ws,
                ));
            }
            WorkspacePathKind::Other => {
                return Err(stage_fail(
                    Stage::WorkspaceCreation,
                    format!(
                        "workspace path {} is not a directory; preserving all contents and refusing recovery",
                        ws.worktree.display()
                    ),
                    &ws,
                ));
            }
        }

        let branch_exists = self
            .git
            .branch_exists(repo, &ws.branch)
            .await
            .map_err(|e| {
                stage_fail(
                    Stage::WorkspaceCreation,
                    format!(
                        "branch inspection failed for expected branch '{}' ({e}); preserving workspace and refusing recovery",
                        ws.branch
                    ),
                    &ws,
                )
            })?;
        if task.branch_inherited && !branch_exists {
            return Err(stage_fail(
                Stage::WorkspaceCreation,
                format!(
                    "inherited branch '{}' is unavailable; refusing to create a replacement branch or fall back to the base branch",
                    ws.branch
                ),
                &ws,
            ));
        }
        let registered = self
            .git
            .worktree_registered(repo, &ws.worktree)
            .await
            .map_err(|e| {
                stage_fail(
                    Stage::WorkspaceCreation,
                    format!(
                        "worktree registration inspection failed for {} ({e}); preserving all contents and refusing destructive recovery",
                        ws.worktree.display()
                    ),
                    &ws,
                )
            })?;
        let mut fresh_branch = false;
        let recovery_note: &str;
        if registered {
            match worktree_kind {
                WorkspacePathKind::Missing => {
                    if !branch_exists {
                        return Err(stage_fail(
                            Stage::WorkspaceCreation,
                            format!(
                                "worktree {} is registered but its directory is missing and expected branch '{}' does not exist; preserving registration and refusing destructive recovery",
                                ws.worktree.display(),
                                ws.branch
                            ),
                            &ws,
                        ));
                    }
                    // Ownership is established: expected path is absent and
                    // the registration is this task's expected worktree.
                    self.git.prune_worktrees(repo, &prep_lock).await.map_err(|e| {
                        stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws)
                    })?;
                    self.detach_branch_holders(repo, &ws.branch, &ws.worktree, &prep_lock)
                        .await
                        .map_err(|e| {
                            stage_fail(
                                Stage::WorkspaceCreation,
                                format!(
                                    "cannot free inherited branch '{}' from another worktree ({e}); preserving workspace",
                                    ws.branch
                                ),
                                &ws,
                            )
                        })?;
                    self.git
                        .add_worktree(repo, &ws.worktree, &ws.branch, &prep_lock)
                        .await
                        .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
                    ws.base_rev = self
                        .git
                        .rev_parse(repo, &ws.branch)
                        .await
                        .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
                    recovery_note = "recreated worktree from branch";
                }
                WorkspacePathKind::Directory => {
                    if !branch_exists {
                        return Err(stage_fail(
                            Stage::WorkspaceCreation,
                            format!(
                                "registered worktree {} exists but expected branch '{}' does not exist; preserving workspace and refusing recovery",
                                ws.worktree.display(),
                                ws.branch
                            ),
                            &ws,
                        ));
                    }
                    let repo_common = self.git.common_git_dir(repo).await.map_err(|e| {
                        stage_fail(
                            Stage::WorkspaceCreation,
                            format!(
                                "cannot inspect repository Git directory for {}: {e}",
                                repo.display()
                            ),
                            &ws,
                        )
                    })?;
                    let worktree_common =
                        self.git.common_git_dir(&ws.worktree).await.map_err(|e| {
                            stage_fail(
                                Stage::WorkspaceCreation,
                                format!(
                                    "registered worktree {} repository inspection failed ({e}); preserving workspace and refusing recovery",
                                    ws.worktree.display()
                                ),
                                &ws,
                            )
                        })?;
                    let same_repo = match (
                        repo_common.canonicalize(),
                        worktree_common.canonicalize(),
                    ) {
                        (Ok(a), Ok(b)) => a == b,
                        _ => false,
                    };
                    if !same_repo {
                        return Err(stage_fail(
                            Stage::WorkspaceCreation,
                            format!(
                                "registered worktree {} does not belong to repository {} (Git common directory mismatch); preserving workspace and refusing recovery",
                                ws.worktree.display(),
                                repo.display()
                            ),
                            &ws,
                        ));
                    }
                    self.git
                        .rev_parse(&ws.worktree, "HEAD")
                        .await
                        .map_err(|e| {
                            stage_fail(
                                Stage::WorkspaceCreation,
                                format!(
                                    "registered worktree {} HEAD inspection failed ({e}); preserving workspace and refusing destructive recovery",
                                    ws.worktree.display()
                                ),
                                &ws,
                            )
                        })?;
                    let branch_now = self
                        .git
                        .current_branch(&ws.worktree)
                        .await
                        .map_err(|e| {
                            stage_fail(
                                Stage::WorkspaceCreation,
                                format!(
                                    "registered worktree {} branch inspection failed ({e}); preserving workspace and refusing recovery",
                                    ws.worktree.display()
                                ),
                                &ws,
                            )
                        })?;
                    let mut recreated_detached = false;
                    if branch_now != ws.branch {
                        if branch_now == "HEAD" && branch_exists {
                            // The worktree was detached so a later chain task
                            // could use the shared branch. Reattach to the
                            // latest branch commit, preserving non-conflicting
                            // local changes. When local changes conflict with
                            // the branch commits, preserve the detached
                            // working directory intact beside the workspace
                            // and recreate a clean worktree from the latest
                            // branch commit instead of discarding work.
                            if let Err(checkout_err) = self
                                .git
                                .checkout_branch(&ws.worktree, &ws.branch, &prep_lock)
                                .await
                            {
                                let mut preserved =
                                    ws.worktree.with_file_name("worktree-preserved");
                                let mut suffix = 1usize;
                                while preserved.exists() {
                                    preserved = ws.worktree
                                        .with_file_name(format!("worktree-preserved-{suffix}"));
                                    suffix += 1;
                                }
                                std::fs::rename(&ws.worktree, &preserved).map_err(|e| {
                                    stage_fail(
                                        Stage::WorkspaceCreation,
                                        format!(
                                            "cannot preserve detached workspace {} beside itself ({e}); refusing recovery",
                                            ws.worktree.display()
                                        ),
                                        &ws,
                                    )
                                })?;
                                self.git
                                    .prune_worktrees(repo, &prep_lock)
                                    .await
                                    .map_err(|e| {
                                        stage_fail(
                                            Stage::WorkspaceCreation,
                                            format!(
                                                "could not reattach detached workspace ({checkout_err}) and pruning its stale registration failed ({e}); preserved files at {}",
                                                preserved.display()
                                            ),
                                            &ws,
                                        )
                                    })?;
                                self.detach_branch_holders(
                                    repo,
                                    &ws.branch,
                                    &ws.worktree,
                                    &prep_lock,
                                )
                                .await
                                .map_err(|e| {
                                    stage_fail(
                                        Stage::WorkspaceCreation,
                                        format!(
                                            "could not free branch '{}' after preserving detached workspace at {} ({e})",
                                            ws.branch,
                                            preserved.display()
                                        ),
                                        &ws,
                                    )
                                })?;
                                self.git
                                    .add_worktree(repo, &ws.worktree, &ws.branch, &prep_lock)
                                    .await
                                    .map_err(|e| {
                                        stage_fail(
                                            Stage::WorkspaceCreation,
                                            format!(
                                                "recreating worktree from branch '{}' failed after preserving detached workspace at {} ({e})",
                                                ws.branch,
                                                preserved.display()
                                            ),
                                            &ws,
                                        )
                                    })?;
                                tracing::warn!(
                                    "detached workspace could not reattach to branch {} ({checkout_err}); preserved dirty copy at {} and recreated worktree from latest branch",
                                    ws.branch,
                                    preserved.display()
                                );
                                recreated_detached = true;
                            } else {
                                let reattached = self
                                    .git
                                    .current_branch(&ws.worktree)
                                    .await
                                    .map_err(|e| {
                                        stage_fail(
                                            Stage::WorkspaceCreation,
                                            format!(
                                                "workspace {} branch inspection after reattach failed ({e}); preserving workspace",
                                                ws.worktree.display()
                                            ),
                                            &ws,
                                        )
                                    })?;
                                if reattached != ws.branch {
                                    return Err(stage_fail(
                                        Stage::WorkspaceCreation,
                                        format!(
                                            "workspace {} reattached to '{}' instead of expected '{}'; preserving workspace",
                                            ws.worktree.display(),
                                            reattached,
                                            ws.branch
                                        ),
                                        &ws,
                                    ));
                                }
                            }
                        } else {
                            return Err(stage_fail(
                                Stage::WorkspaceCreation,
                                format!(
                                    "registered worktree {} is on branch '{}' instead of expected '{}'; preserving workspace and refusing recovery",
                                    ws.worktree.display(),
                                    branch_now,
                                    ws.branch
                                ),
                                &ws,
                            ));
                        }
                    }
                    ws.base_rev = self
                        .git
                        .rev_parse(repo, &ws.branch)
                        .await
                        .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
                    recovery_note = if recreated_detached {
                        "recreated worktree from branch after preserving detached copy"
                    } else {
                        "reusing existing worktree on branch"
                    };
                }
                WorkspacePathKind::Symlink | WorkspacePathKind::Other => {
                    unreachable!("path kind validated above");
                }
            }
        } else {
            let initialize = match worktree_kind {
                WorkspacePathKind::Missing => true,
                WorkspacePathKind::Directory => {
                    let empty = is_directory_empty(&ws.worktree).map_err(|e| {
                        stage_fail(
                            Stage::WorkspaceCreation,
                            format!(
                                "cannot inspect unregistered workspace {} ({e}); preserving contents and refusing recovery",
                                ws.worktree.display()
                            ),
                            &ws,
                        )
                    })?;
                    if !empty {
                        return Err(stage_fail(
                            Stage::WorkspaceCreation,
                            format!(
                                "unregistered non-empty workspace {} is preserved; refusing destructive recovery. Inspect or remove it manually if it is safe to discard.",
                                ws.worktree.display()
                            ),
                            &ws,
                        ));
                    }
                    std::fs::remove_dir(&ws.worktree).map_err(|e| {
                        stage_fail(
                            Stage::WorkspaceCreation,
                            format!(
                                "cannot initialize empty unregistered workspace {} ({e})",
                                ws.worktree.display()
                            ),
                            &ws,
                        )
                    })?;
                    true
                }
                WorkspacePathKind::Symlink | WorkspacePathKind::Other => {
                    unreachable!("path kind validated above");
                }
            };
            debug_assert!(initialize);
            if branch_exists {
                // Expected branch exists (including incomplete DB branch
                // evidence): recreate the workspace from it without creating
                // a duplicate branch.
                self.detach_branch_holders(repo, &ws.branch, &ws.worktree, &prep_lock)
                    .await
                    .map_err(|e| {
                        stage_fail(
                            Stage::WorkspaceCreation,
                            format!(
                                "cannot free branch '{}' from another worktree ({e}); preserving workspace",
                                ws.branch
                            ),
                            &ws,
                        )
                    })?;
                self.git
                    .add_worktree(repo, &ws.worktree, &ws.branch, &prep_lock)
                    .await
                    .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
                ws.base_rev = self
                    .git
                    .rev_parse(repo, &ws.branch)
                    .await
                    .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
                recovery_note = "recreated worktree from branch";
            } else {
                let base_rev = self
                    .git
                    .create_branch(repo, &ws.branch, &config.project.base_branch, &prep_lock)
                    .await
                    .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
                ws.base_rev = base_rev;
                self.git
                    .add_worktree(repo, &ws.worktree, &ws.branch, &prep_lock)
                    .await
                    .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
                fresh_branch = true;
                recovery_note = "initialized worktree on branch";
            }
        }
        if !self
            .store
            .set_workspace_owned(
                &task.id,
                task.claim_generation,
                &ws.dir.display().to_string(),
                &ws.branch,
            )
            .await
            .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?
        {
            return Ok(());
        }
        if fresh_branch {
            let _ = self
                .store
                .record_event_owned(
                    &task.id,
                    task.claim_generation,
                    "workspace_created",
                    &format!(
                        "branch {} from {} ({})",
                        ws.branch, config.project.base_branch, ws.base_rev
                    ),
                )
                .await
                .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
        } else {
            let _ = self
                .store
                .record_event_owned(
                    &task.id,
                    task.claim_generation,
                    "workspace_reused",
                    &format!("{recovery_note} {}", ws.branch),
                )
                .await
                .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
        }

        if self.task_stopped(task).await? {
            return Ok(());
        }

        // Original specification is written once and never rewritten across
        // attempts, preserving the immutable submitted task.
        let spec_path = ws.dir.join("specification.md");
        let has_validation = !config.validation.commands.is_empty();
        let preceding = self
            .preceding_context(task)
            .await
            .map_err(|e| stage_fail(Stage::WorkspaceCreation, e.to_string(), &ws))?;
        let initial_prompt = match preceding.as_deref() {
            Some(context) => {
                build_follow_up_prompt(&task.specification, has_validation, context)
            }
            None => build_executor_prompt(&task.specification, has_validation),
        };
        if matches!(inspect_workspace_path(&spec_path), Ok(WorkspacePathKind::Missing)) {
            std::fs::write(&spec_path, &initial_prompt)
                .map_err(|e| stage_fail(Stage::Execution, e.to_string(), &ws))?;
        }
        drop(prep_lock);

        let max_attempts = executor.max_attempts.max(1);
        let mut attempts_used = task.attempts_used;
        let mut session_id = task.session_id.clone();
        let mut latest_validation_json = task.validation_json.clone();
        let mut latest_output_tail = task.executor_output_tail.clone();
        let mut latest_report: Option<ValidationReport> = latest_validation_json
            .as_deref()
            .and_then(ValidationReport::from_json);
        let mut pending_advisory_repair: Option<PendingAdvisoryRepair> = None;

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
            if self.task_stopped(task).await? {
                return Ok(());
            }
            let attempt = attempts_used + 1;
            let started_at = now_iso();
            let machine = self.store.load_machine_config().map_err(|e| {
                setup(
                    Stage::ExecutorStartup,
                    format!("invalid machine configuration: {e}"),
                )
            })?;
            let is_persistent = executor.session.is_persistent();

            let prompt = if attempt == 1 {
                let mut prompt = initial_prompt.clone();
                if self.store.was_retried(&task.id).await? {
                    prompt.push_str(
                        "\n# Manual retry\n\n\
                         The previous run was aborted before the task completed. This is a fresh \
                         session. The working tree may contain uncommitted changes and untracked \
                         files from that run. Review existing work against the specification before \
                         editing. Keep valid changes, correct incomplete work, and preserve unrelated edits.\n",
                    );
                }
                prompt
            } else {
                if pending_advisory_repair.is_none() && advisor_resolution.enabled {
                    pending_advisory_repair = self
                        .reconstruct_advisory_repair(task, &advisor_resolution)
                        .await
                        .map_err(|e| setup(Stage::Advisory, e.to_string()))?;
                }
                if let Some(repair) = pending_advisory_repair.take() {
                    for finding in &repair.findings {
                        let instructions = format!(
                            "{}\nRepair instructions (mandatory): repair the existing implementation in place so this blocking finding is resolved; address only the stated findings; do not weaken assertions, skip or delete tests, or change acceptance criteria.",
                            advisory_repair_finding_instructions(finding)
                        );
                        let redacted = reporter.redact_text(&instructions);
                        self.store
                            .record_advisor_repair(
                                repair.run_id,
                                repair.round_number,
                                &finding.finding_key,
                                attempt,
                                &redacted,
                            )
                            .await
                            .map_err(|e| setup(Stage::Advisory, e.to_string()))?;
                    }
                    build_advisory_repair_prompt(
                        &task.specification,
                        &repair.findings,
                        repair.validation_report.as_ref(),
                        attempt,
                        max_attempts,
                        is_persistent,
                        has_validation,
                    )
                } else {
                    let report =
                        latest_report.clone().unwrap_or_else(|| fallback_repair_report(task));
                    build_repair_prompt(
                        &task.specification,
                        &report,
                        attempt,
                        max_attempts,
                        is_persistent,
                        has_validation,
                    )
                }
            };

            reporter.set_attempt(attempt);
            reporter
                .emit(
                    LogKind::AttemptStarted,
                    None,
                    serde_json::json!({
                        "attempt": attempt,
                        "max_attempts": max_attempts,
                        "executor_alias": resolved.alias.clone(),
                    }),
                )
                .await?;
            let _ = self
                .store
                .record_event_owned(
                    &task.id,
                    task.claim_generation,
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

            let request = ExecutionRequest::new(
                task.id.clone(),
                ws.worktree.clone(),
                prompt,
                spec_path.clone(),
                config.clone(),
                &project_config_path,
                &machine,
                &machine_config_path,
                attempt,
                max_attempts,
                SessionRequest {
                    mode: executor.session.mode,
                    session_dir: ws.session_dir(),
                    session_id: session_id.clone(),
                },
            )
            .map_err(|e| {
                let (stage, detail) = classify_executor_error(&e);
                stage_fail_full(
                    FailureOutcome::Error,
                    stage,
                    detail,
                    &ws,
                    latest_validation_json.clone(),
                    latest_output_tail.clone(),
                )
            })?;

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
            if self.task_stopped(task).await? {
                return Ok(());
            }
            if executor.session.is_persistent() && outcome.session_id.is_some() {
                let detail = format!(
                    "alias={} backend={}",
                    resolved.alias, session_fingerprint
                );
                let _ = self
                    .store
                    .record_event_owned(
                        &task.id,
                        task.claim_generation,
                        "session_backend",
                        &detail,
                    )
                    .await?;
            }
            let _ = self
                .store
                .record_event_owned(
                    &task.id,
                    task.claim_generation,
                    "executor_finished",
                    &format!(
                        "attempt={} alias={} success={} timed_out={} exit={:?}",
                        attempt,
                        resolved.alias,
                        outcome.success,
                        outcome.timed_out,
                        outcome.exit_code
                    ),
                )
                .await?;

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
                    "executor alias '{}' exceeded {}s and was terminated",
                    resolved.alias, executor.timeout_seconds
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

            // Record whether the attempt produced an implementation. Independent
            // validation must still run for an unchanged workspace so a failing
            // suite is classified as FAILED/EXHAUSTED; only a passing or skipped
            // validation with no changes is a ChangeVerification error.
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

            if self.task_stopped(task).await? {
                return Ok(());
            }

            // --- Independent validation (or intentional skip) ---
            if !has_validation {
                let report = ValidationReport::skipped();
                let report_json = serde_json::to_string(&report).ok();
                let _ = self
                    .store
                    .record_event_owned(
                        &task.id,
                        task.claim_generation,
                        "validation_skipped",
                        "no validation commands configured",
                    )
                    .await?;
                if self.task_stopped(task).await? {
                    return Ok(());
                }
                if !changed {
                    return self
                        .fail_without_implementation_changes(
                            task,
                            reporter,
                            &ws,
                            attempt,
                            max_attempts,
                            &started_at,
                            &outcome,
                            evidence_tail,
                            report_json,
                            Some("SKIPPED"),
                            session_id,
                        )
                        .await;
                }
                let step = self
                    .review_before_finalize(
                        task,
                        reporter,
                        &ws,
                        &config,
                        &machine,
                        &machine_config_path,
                        &advisor_resolution,
                        &resolved,
                        &project_config_path,
                        &project_config_text,
                        preceding.as_deref(),
                        has_validation,
                        attempt,
                        max_attempts,
                        &started_at,
                        &outcome,
                        evidence_tail.clone(),
                        report_json.clone(),
                        Some("SKIPPED"),
                        Some(&report),
                        session_id.clone(),
                    )
                    .await?;
                match step {
                    ReviewStep::Finalize {
                        expected_candidate,
                        warnings,
                    } => {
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
                                expected_candidate,
                                warnings,
                            )
                            .await;
                    }
                    ReviewStep::Repair {
                        run_id,
                        round_number,
                        findings,
                        validation_report,
                    } => {
                        pending_advisory_repair = Some(PendingAdvisoryRepair {
                            run_id,
                            round_number,
                            findings,
                            validation_report,
                        });
                        attempts_used = attempt;
                        continue;
                    }
                    ReviewStep::Stopped => return Ok(()),
                }
            }

            if !self
                .store
                .set_validating_owned(&task.id, task.claim_generation)
                .await
                .map_err(|e| stage_setup(Stage::Validation, e.to_string()))?
            {
                return Ok(());
            }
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
            if self.task_stopped(task).await? {
                return Ok(());
            }

            match (report.skipped, report.verdict) {
                (_, Some(ValidationVerdict::Pass)) => {
                    if self.task_stopped(task).await? {
                        return Ok(());
                    }
                    if !changed {
                        return self
                            .fail_without_implementation_changes(
                                task,
                                reporter,
                                &ws,
                                attempt,
                                max_attempts,
                                &started_at,
                                &outcome,
                                evidence_tail,
                                validation_json,
                                Some(&verdict_str),
                                session_id,
                            )
                            .await;
                    }
                    let step = self
                        .review_before_finalize(
                            task,
                            reporter,
                            &ws,
                            &config,
                            &machine,
                            &machine_config_path,
                            &advisor_resolution,
                            &resolved,
                            &project_config_path,
                            &project_config_text,
                            preceding.as_deref(),
                            has_validation,
                            attempt,
                            max_attempts,
                            &started_at,
                            &outcome,
                            evidence_tail.clone(),
                            validation_json.clone(),
                            Some(&verdict_str),
                            Some(&report),
                            session_id.clone(),
                        )
                        .await?;
                    match step {
                        ReviewStep::Finalize {
                            expected_candidate,
                            warnings,
                        } => {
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
                                    expected_candidate,
                                    warnings,
                                )
                                .await;
                        }
                        ReviewStep::Repair {
                            run_id,
                            round_number,
                            findings,
                            validation_report,
                        } => {
                            pending_advisory_repair = Some(PendingAdvisoryRepair {
                                run_id,
                                round_number,
                                findings,
                                validation_report,
                            });
                            attempts_used = attempt;
                            continue;
                        }
                        ReviewStep::Stopped => return Ok(()),
                    }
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
                        .set_running_for_repair_owned(
                            &task.id,
                            task.claim_generation,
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

    async fn task_stopped(&self, task: &TaskRecord) -> Result<bool> {
        match self.store.get_task(&task.id).await? {
            None => Ok(true),
            Some(current) => Ok(
                current.claim_generation != task.claim_generation
                    || !matches!(current.state, TaskState::Running | TaskState::Validating),
            ),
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
        let _ = self
            .store
            .record_attempt_owned(
                &NewAttempt {
                    task_id: task.id.clone(),
                    attempt_number: attempt,
                    max_attempts,
                    started_at,
                    finished_at: now_iso(),
                    executor_success: outcome.map(|o| o.success),
                    exit_code: outcome.and_then(|o| o.exit_code),
                    timed_out: outcome.map(|o| o.timed_out).unwrap_or(false),
                    output_tail,
                    validation_verdict: validation_verdict.map(str::to_string),
                    validation_json,
                    session_id,
                    outcome: attempt_outcome.to_string(),
                    error_detail,
                },
                task.claim_generation,
            )
            .await?;
        Ok(())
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
    async fn fail_without_implementation_changes(
        &self,
        task: &TaskRecord,
        reporter: &Arc<LogReporter>,
        ws: &TaskWorkspace,
        attempt: u32,
        max_attempts: u32,
        started_at: &str,
        outcome: &ExecutionOutcome,
        evidence_tail: Option<String>,
        validation_json: Option<String>,
        validation_verdict: Option<&str>,
        session_id: Option<String>,
    ) -> std::result::Result<(), PipelineFailure> {
        let detail = "executor produced no implementation changes".to_string();
        self.persist_attempt_outcome(
            task,
            reporter,
            ws,
            attempt,
            max_attempts,
            started_at,
            Some(outcome),
            evidence_tail.clone(),
            validation_json.clone(),
            validation_verdict,
            session_id,
            "ERROR",
            Some(detail.clone()),
        )
        .await?;
        Err(stage_fail_full(
            FailureOutcome::Error,
            Stage::ChangeVerification,
            detail,
            ws,
            validation_json,
            evidence_tail,
        ))
    }

    async fn reconstruct_advisory_repair(
        &self,
        task: &TaskRecord,
        advisor: &AdvisorResolution,
    ) -> Result<Option<PendingAdvisoryRepair>> {
        if !advisor.enabled {
            return Ok(None);
        }
        let run_number = self.store.advisor_run_number(&task.id).await?;
        let Some(run) = self.store.advisor_run_for_task(&task.id, run_number).await? else {
            return Ok(None);
        };
        let findings = self.store.advisor_findings(run.id).await?;
        let open: Vec<AdvisorFinding> = findings
            .into_iter()
            .filter(|finding| finding.status == "open")
            .collect();
        if open.is_empty() {
            return Ok(None);
        }
        let Some(latest) = self.store.advisor_latest_completed_review(run.id).await? else {
            return Ok(None);
        };
        if latest.verdict.as_deref() != Some("blockers") {
            return Ok(None);
        }
        let last_report = task
            .validation_json
            .as_deref()
            .and_then(ValidationReport::from_json);
        if let Some(report) = &last_report {
            if matches!(
                report.verdict,
                Some(ValidationVerdict::Fail) | Some(ValidationVerdict::Error)
            ) {
                return Ok(None);
            }
        }
        Ok(Some(PendingAdvisoryRepair {
            run_id: run.id,
            round_number: latest.round_number,
            findings: open,
            validation_report: last_report,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    async fn review_before_finalize(
        &self,
        task: &TaskRecord,
        reporter: &Arc<LogReporter>,
        ws: &TaskWorkspace,
        config: &ProjectConfig,
        machine: &crate::secrets::MachineConfig,
        machine_config_path: &Path,
        advisor: &AdvisorResolution,
        resolved_impl: &ResolvedExecutor,
        project_config_path: &Path,
        project_config_text: &str,
        preceding_context: Option<&str>,
        has_validation: bool,
        attempt: u32,
        max_attempts: u32,
        started_at: &str,
        execution_outcome: &ExecutionOutcome,
        evidence_tail: Option<String>,
        validation_json: Option<String>,
        validation_verdict: Option<&str>,
        validation_report: Option<&ValidationReport>,
        session_id: Option<String>,
    ) -> std::result::Result<ReviewStep, PipelineFailure> {
        let run_number = self
            .store
            .advisor_run_number(&task.id)
            .await
            .map_err(|e| stage_setup(Stage::Advisory, e.to_string()))?;
        let spec_identity = advisor::content_hash(task.specification.as_bytes());

        if !advisor.enabled {
            let policy_json = serde_json::to_string(&advisor.policy)
                .unwrap_or_else(|_| "{}".to_string());
            let run = self
                .store
                .get_or_create_advisor_run(
                    &task.id,
                    run_number,
                    "SKIPPED",
                    advisor.policy.executor.as_deref(),
                    &policy_json,
                    0,
                    advisor.policy.strict,
                    &spec_identity,
                )
                .await
                .map_err(|e| stage_setup(Stage::Advisory, e.to_string()))?;
            let _ = reporter
                .emit_scoped(
                    LogKind::ReviewSkipped,
                    None,
                    serde_json::json!({
                        "run": run.run_number,
                        "attempt": attempt,
                        "reason": "advisor review is not enabled",
                        "rounds_used": 0,
                        "max_rounds": 0,
                        "strict": run.strict,
                    }),
                    Some(LogRole::Advisor),
                    Some(run.run_number),
                    None,
                )
                .await;
            return Ok(ReviewStep::Finalize {
                expected_candidate: None,
                warnings: Vec::new(),
            });
        }

        let Some(resolved_advisor) = advisor.resolved.as_ref() else {
            return Err(stage_fail_full(
                FailureOutcome::Error,
                Stage::Advisory,
                "advisor review is enabled but the reviewer alias was not resolved".to_string(),
                ws,
                validation_json,
                evidence_tail,
            ));
        };
        let policy_json =
            serde_json::to_string(&advisor.policy).unwrap_or_else(|_| "{}".to_string());
        let run = self
            .store
            .get_or_create_advisor_run(
                &task.id,
                run_number,
                "IN_PROGRESS",
                Some(&resolved_advisor.alias),
                &policy_json,
                advisor.policy.max_rounds,
                advisor.policy.strict,
                &spec_identity,
            )
            .await
            .map_err(|e| stage_setup(Stage::Advisory, e.to_string()))?;
        let max_rounds = if run.max_rounds > 0 {
            run.max_rounds
        } else {
            advisor.policy.max_rounds.max(1)
        };
        let strict = run.strict;
        let used_rounds = self
            .store
            .advisor_completed_round_count(run.id)
            .await
            .map_err(|e| stage_setup(Stage::Advisory, e.to_string()))?;
        let round_number = used_rounds + 1;
        let mode = if used_rounds == 0 {
            ReviewMode::Discovery
        } else {
            ReviewMode::Verification
        };
        let findings = self
            .store
            .advisor_findings(run.id)
            .await
            .map_err(|e| stage_setup(Stage::Advisory, e.to_string()))?;
        let previous_decisions = self
            .store
            .advisor_decisions(run.id)
            .await
            .map_err(|e| stage_setup(Stage::Advisory, e.to_string()))?;
        let open_findings: Vec<AdvisorFinding> = findings
            .iter()
            .filter(|finding| finding.status == "open")
            .cloned()
            .collect();
        let open_ids: Vec<String> = open_findings
            .iter()
            .map(|finding| finding.finding_key.clone())
            .collect();

        if self.task_stopped(task).await? {
            return Ok(ReviewStep::Stopped);
        }

        let run_dir = ws.dir.join("advisor").join(format!("run-{run_number}"));
        let snap_dir = run_dir.join(format!("snap-{round_number}"));
        let capture = advisor::capture_candidate(
            &self.git,
            &ws.worktree,
            &ws.base_rev,
            Some(&snap_dir),
        )
        .await
        .map_err(|e| {
            stage_fail_full(
                FailureOutcome::Error,
                Stage::Advisory,
                format!("failed to capture candidate for advisory review: {e}"),
                ws,
                validation_json.clone(),
                evidence_tail.clone(),
            )
        })?;
        let changes_since_prior = if round_number > 1 {
            let prev = run_dir.join(format!("snap-{}", round_number - 1));
            advisor::diff_snapshots(&self.git, &prev, &snap_dir)
                .await
                .unwrap_or_else(|e| {
                    format!("(unable to compute changes since prior review: {e})\n")
                })
        } else {
            String::new()
        };

        let fallback_report = ValidationReport::skipped();
        let report_ref: &ValidationReport = validation_report.unwrap_or(&fallback_report);
        let validation_label = if !has_validation || report_ref.skipped {
            "SKIPPED (no validation commands configured)".to_string()
        } else {
            report_ref.verdict_str().to_string()
        };
        let repair_summary = if mode == ReviewMode::Verification {
            format!(
                "Implementation/repair attempt {} of {} (executor alias '{}') produced the current candidate after advisory round {} reported blockers. Latest validation: {}.",
                attempt,
                max_attempts,
                resolved_impl.alias,
                round_number.saturating_sub(1),
                validation_label
            )
        } else {
            String::new()
        };
        let project_rules = project_rules_text(project_config_path, project_config_text);
        let mut read_only_context = format!(
            "Candidate worktree: {}\nStarting revision: {}\nThe candidate checkout and original checkout are read-only for the reviewer; only the isolated scratch directory is writable.\n",
            ws.worktree.display(),
            ws.base_rev
        );
        if let Some(context) = preceding_context {
            read_only_context.push('\n');
            read_only_context.push_str(context);
        }
        let prompt = advisor::build_review_prompt(&ReviewPromptInput {
            task_id: &task.id,
            specification: &task.specification,
            project_rules: &project_rules,
            diff: &capture.diff,
            changes_since_prior: &changes_since_prior,
            validation: report_ref,
            has_validation,
            read_only_context: &read_only_context,
            round: round_number,
            max_rounds,
            mode,
            open_findings: &open_findings,
            previous_decisions: &previous_decisions,
            repair_summary: &repair_summary,
        });
        let context_value = serde_json::json!({
            "round": round_number,
            "max_rounds": max_rounds,
            "mode": mode.as_str(),
            "attempt": attempt,
            "max_attempts": max_attempts,
            "open_ids": &open_ids,
            "previous_decisions": previous_decisions.iter().map(|d| serde_json::json!({
                "id": &d.finding_key,
                "round": d.round_number,
                "decision": &d.decision,
                "reason": &d.reason,
            })).collect::<Vec<_>>(),
            "repair_summary": &repair_summary,
            "changes_since_prior": cap_text(&changes_since_prior, 64_000),
            "validation": report_ref,
            "candidate_identity": &capture.identity,
            "spec_identity": &spec_identity,
            "candidate_paths": &capture.paths,
        });
        let context_json = reporter.redact_text(
            &serde_json::to_string(&context_value).unwrap_or_default(),
        );
        let repair_context_json = if mode == ReviewMode::Verification {
            Some(reporter.redact_text(
                &serde_json::to_string(&serde_json::json!({
                    "repair_summary": &repair_summary,
                    "changes_since_prior": cap_text(&changes_since_prior, 64_000),
                    "open_ids": &open_ids,
                    "latest_validation": &validation_label,
                }))
                .unwrap_or_default(),
            ))
        } else {
            None
        };

        let effective_permission = crate::config::effective_permissions(
            config.permissions.as_ref(),
            project_config_path,
            machine.permissions.as_ref(),
            machine_config_path,
        )
        .map_err(|e| {
            stage_fail_full(
                FailureOutcome::Error,
                Stage::Advisory,
                format!("invalid permissions for advisory review: {e}"),
                ws,
                validation_json.clone(),
                evidence_tail.clone(),
            )
        })?;
        let invocation_seq = self
            .store
            .advisor_review_count(run.id)
            .await
            .map_err(|e| stage_setup(Stage::Advisory, e.to_string()))?
            + 1;
        let scratch_dir = run_dir.join(format!("scratch-r{round_number}-{invocation_seq}"));
        if scratch_dir.exists() {
            let _ = std::fs::remove_dir_all(&scratch_dir);
        }
        std::fs::create_dir_all(&scratch_dir).map_err(|e| {
            stage_fail_full(
                FailureOutcome::Error,
                Stage::Advisory,
                format!(
                    "cannot create isolated advisor scratch directory {}: {e}",
                    scratch_dir.display()
                ),
                ws,
                validation_json.clone(),
                evidence_tail.clone(),
            )
        })?;
        let review_started_at = now_iso();
        let start = NewAdvisorReviewStart {
            run_id: run.id,
            round_number,
            mode: mode.as_str().to_string(),
            attempt_number: attempt,
            started_at: review_started_at,
            candidate_identity: capture.identity.clone(),
            spec_identity: spec_identity.clone(),
            validation_json: validation_json.clone(),
            context_json: Some(context_json),
            repair_context_json,
        };
        let Some(review_id) = self
            .store
            .start_advisor_review(task.claim_generation, &task.id, &start)
            .await
            .map_err(|e| stage_setup(Stage::Advisory, e.to_string()))?
        else {
            return Ok(ReviewStep::Stopped);
        };
        let request = AdvisorRequest {
            task_id: task.id.clone(),
            worktree: ws.worktree.clone(),
            scratch_dir,
            spec_path: ws.dir.join("specification.md"),
            prompt,
            reviewer: resolved_advisor.executor.clone(),
            project_name: config.project.name.clone(),
            base_branch: config.project.base_branch.clone(),
            permission: effective_permission,
            round: round_number,
            mode: mode.as_str().to_string(),
            logging: config.logging.clone(),
        };
        let _ = reporter
            .emit_scoped(
                LogKind::ReviewStarted,
                None,
                serde_json::json!({
                    "review_id": review_id,
                    "run": run.run_number,
                    "round": round_number,
                    "mode": mode.as_str(),
                    "attempt": attempt,
                    "max_attempts": max_attempts,
                    "max_rounds": max_rounds,
                    "reviewer": &resolved_advisor.alias,
                    "strict": strict,
                    "candidate_identity": &capture.identity,
                    "spec_identity": &spec_identity,
                }),
                Some(LogRole::Advisor),
                Some(run.run_number),
                Some(round_number),
            )
            .await;
        let review_scope =
            reporter.enter_scope(Some(LogRole::Advisor), Some(run.run_number), Some(round_number));
        let review_clock = std::time::Instant::now();
        let review_result = self.executor.review(request, Some(reporter.clone())).await;
        let review_duration_ms = review_clock.elapsed().as_millis() as u64;
        drop(review_scope);
        let finished_at = now_iso();

        let current = self
            .store
            .get_task(&task.id)
            .await
            .map_err(|e| stage_setup(Stage::Advisory, e.to_string()))?;
        let still_owned = matches!(
            &current,
            Some(t)
                if t.claim_generation == task.claim_generation
                    && matches!(t.state, TaskState::Running | TaskState::Validating)
        );
        if !still_owned {
            if let Some(t) = &current {
                if t.claim_generation == task.claim_generation
                    && matches!(t.state, TaskState::Paused | TaskState::Discarding)
                {
                    let detail = match &review_result {
                        Ok(outcome) if outcome.timed_out => {
                            "advisory invocation interrupted by owner action".to_string()
                        }
                        Ok(outcome) if !outcome.success => format!(
                            "advisory invocation interrupted by owner action (exit code {:?})",
                            outcome.exit_code
                        ),
                        Ok(_) => "advisory invocation interrupted by owner action".to_string(),
                        Err(e) => format!("advisory invocation interrupted by owner action: {e}"),
                    };
                    let redacted = reporter.redact_text(&detail);
                    let _ = self
                        .store
                        .record_advisor_review_interrupted(
                            review_id,
                            task.claim_generation,
                            &redacted,
                        )
                        .await;
                    let _ = reporter
                        .emit_scoped(
                            LogKind::ReviewFailed,
                            None,
                            serde_json::json!({
                                "review_id": review_id,
                                "run": run.run_number,
                                "round": round_number,
                                "mode": mode.as_str(),
                                "attempt": attempt,
                                "error_kind": "interrupted",
                                "detail": redacted,
                                "candidate_identity": &capture.identity,
                            }),
                            Some(LogRole::Advisor),
                            Some(run.run_number),
                            Some(round_number),
                        )
                        .await;
                }
            }
            return Ok(ReviewStep::Stopped);
        }

        let attempt_result = match review_result {
            Err(e) => ReviewAttemptResult::Error {
                kind: classify_advisory_error(&e).to_string(),
                detail: reporter.redact_text(&format!("advisory review failed: {e}")),
                response_json: None,
            },
            Ok(outcome) if outcome.timed_out => ReviewAttemptResult::Error {
                kind: "timeout".to_string(),
                detail: reporter.redact_text(&outcome.output),
                response_json: None,
            },
            Ok(outcome) if !outcome.success => {
                let tail = reporter.redact_text(&outcome.output);
                ReviewAttemptResult::Error {
                    kind: "process_failure".to_string(),
                    detail: format!(
                        "advisory reviewer exited with code {:?}: {}",
                        outcome.exit_code,
                        tail.trim()
                    ),
                    response_json: (!tail.trim().is_empty()).then_some(tail),
                }
            }
            Ok(outcome) => {
                let raw = reporter.redact_text(&outcome.output);
                let parsed = match mode {
                    ReviewMode::Discovery => {
                        advisor::parse_discovery_response(&raw).map(ParsedReview::Discovery)
                    }
                    ReviewMode::Verification => {
                        advisor::parse_verification_response(&raw, &open_ids)
                            .map(ParsedReview::Verification)
                    }
                };
                match parsed {
                    Ok(parsed) => ReviewAttemptResult::Valid {
                        parsed,
                        response_json: raw,
                    },
                    Err(message) => ReviewAttemptResult::Error {
                        kind: "invalid_response".to_string(),
                        detail: reporter.redact_text(&format!(
                            "invalid advisory response: {message}"
                        )),
                        response_json: Some(raw),
                    },
                }
            }
        };

        match attempt_result {
            ReviewAttemptResult::Error {
                kind,
                detail,
                response_json,
            } => {
                let capped_response = response_json.as_deref().map(|r| cap_text(r, 100_000));
                let recorded = self
                    .store
                    .record_advisor_review_error(
                        task.claim_generation,
                        &task.id,
                        run.id,
                        review_id,
                        &finished_at,
                        &kind,
                        &detail,
                        capped_response.as_deref(),
                    )
                    .await
                    .map_err(|e| stage_setup(Stage::Advisory, e.to_string()))?;
                if !recorded {
                    return Ok(ReviewStep::Stopped);
                }
                let _ = reporter
                    .emit_scoped(
                        LogKind::ReviewFailed,
                        None,
                        serde_json::json!({
                            "review_id": review_id,
                            "run": run.run_number,
                            "round": round_number,
                            "mode": mode.as_str(),
                            "attempt": attempt,
                            "error_kind": &kind,
                            "detail": &detail,
                            "candidate_identity": &capture.identity,
                        }),
                        Some(LogRole::Advisor),
                        Some(run.run_number),
                        Some(round_number),
                    )
                    .await;
                let _ = self
                    .store
                    .record_event_owned(
                        &task.id,
                        task.claim_generation,
                        "advisory_error",
                        &format!("{kind}: {detail}"),
                    )
                    .await;
                self.persist_attempt_outcome(
                    task,
                    reporter,
                    ws,
                    attempt,
                    max_attempts,
                    started_at,
                    Some(execution_outcome),
                    evidence_tail.clone(),
                    validation_json.clone(),
                    validation_verdict,
                    session_id,
                    "ERROR",
                    Some(detail.clone()),
                )
                .await?;
                if self.task_stopped(task).await? {
                    return Ok(ReviewStep::Stopped);
                }
                return Err(stage_fail_full(
                    FailureOutcome::Error,
                    Stage::Advisory,
                    detail,
                    ws,
                    validation_json,
                    evidence_tail,
                ));
            }
            ReviewAttemptResult::Valid {
                parsed,
                response_json,
            } => {
                let mut next_index = next_finding_index(&findings);
                let make_finding = |details: &advisor::FindingDetails,
                                    origin: &str,
                                    key: String|
                 -> NewAdvisorFinding {
                    NewAdvisorFinding {
                        finding_key: key,
                        origin: origin.to_string(),
                        basis: details.basis.as_ref().map(|v| reporter.redact_text(v)),
                        statement: reporter.redact_text(&details.statement),
                        requirement: reporter.redact_text(&details.requirement),
                        evidence: reporter.redact_text(&details.evidence),
                        location: details.location.as_ref().map(|v| reporter.redact_text(v)),
                        consequence: reporter.redact_text(&details.consequence),
                        expected: reporter.redact_text(&details.expected),
                        causal_evidence: details
                            .causal_evidence
                            .as_ref()
                            .map(|v| reporter.redact_text(v)),
                        discovered_round: round_number,
                        discovered_attempt: attempt,
                    }
                };
                let (verdict_str, approved, new_findings, new_decisions, resolved_keys) =
                    match parsed {
                        ParsedReview::Discovery(discovery) => {
                            let verdict = discovery.verdict.clone();
                            let mut new_findings = Vec::new();
                            for details in &discovery.findings {
                                let key = format!("F{next_index}");
                                next_index += 1;
                                new_findings.push(make_finding(details, "discovery", key));
                            }
                            let approved = verdict == advisor::ReviewVerdict::Approve;
                            (
                                verdict.as_str().to_string(),
                                approved,
                                new_findings,
                                Vec::new(),
                                Vec::new(),
                            )
                        }
                        ParsedReview::Verification(verification) => {
                            let verdict = verification.verdict.clone();
                            let mut new_decisions = Vec::new();
                            let mut resolved_keys = Vec::new();
                            for decision in &verification.decisions {
                                let value = if decision.resolved {
                                    "resolved"
                                } else {
                                    "unresolved"
                                };
                                if decision.resolved {
                                    resolved_keys.push(decision.id.clone());
                                }
                                new_decisions.push(NewAdvisorDecision {
                                    finding_key: decision.id.clone(),
                                    round_number,
                                    decision: value.to_string(),
                                    reason: reporter.redact_text(&decision.reason),
                                });
                            }
                            let mut new_findings = Vec::new();
                            for details in &verification.regressions {
                                let key = format!("F{next_index}");
                                next_index += 1;
                                new_findings
                                    .push(make_finding(details, "repair_regression", key));
                            }
                            let approved = verdict == advisor::ReviewVerdict::Approve;
                            (
                                verdict.as_str().to_string(),
                                approved,
                                new_findings,
                                new_decisions,
                                resolved_keys,
                            )
                        }
                    };
                let round_remaining = round_number < max_rounds;
                let attempt_remaining = attempt < max_attempts;
                let (run_status, exhaustion_cause, run_finished_at) = if approved {
                    (
                        "APPROVED".to_string(),
                        None,
                        Some(finished_at.clone()),
                    )
                } else if round_remaining && attempt_remaining {
                    ("IN_PROGRESS".to_string(), None, None)
                } else {
                    let cause = match (round_remaining, attempt_remaining) {
                        (false, false) => "both",
                        (false, true) => "round_budget",
                        (true, false) => "attempt_budget",
                        _ => unreachable!("at least one budget is exhausted"),
                    };
                    (
                        "EXHAUSTED".to_string(),
                        Some(cause.to_string()),
                        Some(finished_at.clone()),
                    )
                };
                let completion = AdvisorReviewCompletion {
                    run_id: run.id,
                    review_id,
                    verdict: verdict_str,
                    finished_at: finished_at.clone(),
                    response_json: Some(cap_text(&response_json, 100_000)),
                    findings: new_findings,
                    decisions: new_decisions,
                    resolved_finding_keys: resolved_keys,
                    run_status: run_status.clone(),
                    exhaustion_cause: exhaustion_cause.clone(),
                    run_finished_at: run_finished_at.clone(),
                };
                let committed = self
                    .store
                    .complete_advisor_review(
                        task.claim_generation,
                        &task.id,
                        &completion,
                    )
                    .await
                    .map_err(|e| stage_setup(Stage::Advisory, e.to_string()))?;
                if !committed {
                    return Ok(ReviewStep::Stopped);
                }
                let created_keys: Vec<String> = completion
                    .findings
                    .iter()
                    .map(|finding| finding.finding_key.clone())
                    .collect();
                let unresolved_decision_keys: Vec<String> = completion
                    .decisions
                    .iter()
                    .filter(|decision| decision.decision != "resolved")
                    .map(|decision| decision.finding_key.clone())
                    .collect();
                let _ = reporter
                    .emit_scoped(
                        LogKind::ReviewFinished,
                        None,
                        serde_json::json!({
                            "review_id": review_id,
                            "run": run.run_number,
                            "round": round_number,
                            "mode": mode.as_str(),
                            "attempt": attempt,
                            "verdict": &completion.verdict,
                            "run_status": &completion.run_status,
                            "strict": strict,
                            "exhaustion_cause": &completion.exhaustion_cause,
                            "candidate_identity": &capture.identity,
                            "duration_ms": review_duration_ms,
                            "created": &created_keys,
                            "resolved": &completion.resolved_finding_keys,
                            "unresolved": &unresolved_decision_keys,
                        }),
                        Some(LogRole::Advisor),
                        Some(run.run_number),
                        Some(round_number),
                    )
                    .await;
                for finding in &completion.findings {
                    let _ = reporter
                        .emit_scoped(
                            LogKind::FindingCreated,
                            None,
                            serde_json::json!({
                                "review_id": review_id,
                                "run": run.run_number,
                                "round": round_number,
                                "attempt": attempt,
                                "id": &finding.finding_key,
                                "origin": &finding.origin,
                                "basis": &finding.basis,
                                "statement": &finding.statement,
                                "requirement": &finding.requirement,
                                "evidence": &finding.evidence,
                                "location": &finding.location,
                                "consequence": &finding.consequence,
                                "expected": &finding.expected,
                                "causal_evidence": &finding.causal_evidence,
                                "discovered_round": finding.discovered_round,
                                "discovered_attempt": finding.discovered_attempt,
                            }),
                            Some(LogRole::Advisor),
                            Some(run.run_number),
                            Some(round_number),
                        )
                        .await;
                }
                for decision in &completion.decisions {
                    let kind = if decision.decision == "resolved" {
                        LogKind::FindingResolved
                    } else {
                        LogKind::FindingRejected
                    };
                    let _ = reporter
                        .emit_scoped(
                            kind,
                            None,
                            serde_json::json!({
                                "review_id": review_id,
                                "run": run.run_number,
                                "round": round_number,
                                "attempt": attempt,
                                "id": &decision.finding_key,
                                "decision": &decision.decision,
                                "reason": &decision.reason,
                            }),
                            Some(LogRole::Advisor),
                            Some(run.run_number),
                            Some(round_number),
                        )
                        .await;
                }
                if approved {
                    let _ = self
                        .store
                        .record_event_owned(
                            &task.id,
                            task.claim_generation,
                            "advisory_approved",
                            &format!(
                                "round {round_number}/{max_rounds} reviewer '{}' approved candidate {}",
                                resolved_advisor.alias, capture.identity
                            ),
                        )
                        .await;
                    return Ok(ReviewStep::Finalize {
                        expected_candidate: Some(capture.identity),
                        warnings: Vec::new(),
                    });
                }
                let after_findings = self
                    .store
                    .advisor_findings(run.id)
                    .await
                    .map_err(|e| stage_setup(Stage::Advisory, e.to_string()))?;
                let after_decisions = self
                    .store
                    .advisor_decisions(run.id)
                    .await
                    .map_err(|e| stage_setup(Stage::Advisory, e.to_string()))?;
                if run_status == "IN_PROGRESS" {
                    let open_after: Vec<AdvisorFinding> = after_findings
                        .into_iter()
                        .filter(|finding| finding.status == "open")
                        .collect();
                    let ids = open_after
                        .iter()
                        .map(|finding| finding.finding_key.clone())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let detail = format!(
                        "advisory round {round_number}/{max_rounds} blocked on: {ids}"
                    );
                    self.persist_attempt_outcome(
                        task,
                        reporter,
                        ws,
                        attempt,
                        max_attempts,
                        started_at,
                        Some(execution_outcome),
                        evidence_tail.clone(),
                        validation_json.clone(),
                        validation_verdict,
                        session_id.clone(),
                        "FAILED",
                        Some(detail.clone()),
                    )
                    .await?;
                    let still_active = self
                        .store
                        .set_running_for_repair_owned(
                            &task.id,
                            task.claim_generation,
                            &format!(
                                "advisory blockers on attempt {attempt}/{max_attempts}; starting repair"
                            ),
                        )
                        .await
                        .map_err(|e| stage_setup(Stage::Advisory, e.to_string()))?;
                    if !still_active {
                        return Ok(ReviewStep::Stopped);
                    }
                    let _ = self
                        .store
                        .record_event_owned(
                            &task.id,
                            task.claim_generation,
                            "advisory_blocked",
                            &format!("round {round_number}/{max_rounds}: {detail}"),
                        )
                        .await;
                    return Ok(ReviewStep::Repair {
                        run_id: run.id,
                        round_number,
                        findings: open_after,
                        validation_report: validation_report.cloned(),
                    });
                }
                let warnings = unresolved_warning_lines(&after_findings, &after_decisions);
                let cause = exhaustion_cause.as_deref().unwrap_or("both");
                let ids: Vec<String> = after_findings
                    .iter()
                    .filter(|finding| finding.status == "open")
                    .map(|finding| finding.finding_key.clone())
                    .collect();
                let _ = reporter
                    .emit_scoped(
                        LogKind::ReviewExhausted,
                        None,
                        serde_json::json!({
                            "review_id": review_id,
                            "run": run.run_number,
                            "round": round_number,
                            "attempt": attempt,
                            "rounds_used": round_number,
                            "max_rounds": max_rounds,
                            "max_attempts": max_attempts,
                            "exhaustion_cause": cause,
                            "strict": strict,
                            "unresolved": &ids,
                        }),
                        Some(LogRole::Advisor),
                        Some(run.run_number),
                        Some(round_number),
                    )
                    .await;
                let _ = self
                    .store
                    .record_event_owned(
                        &task.id,
                        task.claim_generation,
                        "advisory_exhausted",
                        &format!(
                            "exhaustion_cause={cause}; unresolved={}; strict={strict}",
                            if ids.is_empty() {
                                "none".to_string()
                            } else {
                                ids.join(",")
                            }
                        ),
                    )
                    .await;
                if strict {
                    let detail = format!(
                        "advisory blockers remain after {round_number}/{max_rounds} rounds and {attempt}/{max_attempts} attempts (exhaustion cause: {cause}); unresolved: {}",
                        warnings.join(" | ")
                    );
                    self.persist_attempt_outcome(
                        task,
                        reporter,
                        ws,
                        attempt,
                        max_attempts,
                        started_at,
                        Some(execution_outcome),
                        evidence_tail.clone(),
                        validation_json.clone(),
                        validation_verdict,
                        session_id,
                        "EXHAUSTED",
                        Some(detail.clone()),
                    )
                    .await?;
                    if self.task_stopped(task).await? {
                        return Ok(ReviewStep::Stopped);
                    }
                    return Err(stage_fail_full(
                        FailureOutcome::Exhausted,
                        Stage::Advisory,
                        detail,
                        ws,
                        validation_json,
                        evidence_tail,
                    ));
                }
                return Ok(ReviewStep::Finalize {
                    expected_candidate: Some(capture.identity),
                    warnings,
                });
            }
        }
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
        expected_candidate: Option<String>,
        warnings: Vec<String>,
    ) -> std::result::Result<(), PipelineFailure> {
        // Hold the per-task lock across the ownership check, commit, final
        // evidence and worktree cleanup so owner pause/resume/discard and a
        // newer execution serialize with this destructive workspace path.
        // Lock acquisition also refuses transfer while an older Git
        // mutation process tree still holds the per-task mutation witness.
        let lock = TaskLock::acquire(&task.id).await?;
        if self.task_stopped(task).await? {
            return Ok(());
        }
        if let Some(expected) = expected_candidate.as_deref() {
            let current = match advisor::candidate_identity(&self.git, &ws.worktree, &ws.base_rev)
                .await
            {
                Ok(identity) => identity,
                Err(e) => {
                    let detail =
                        format!("failed to re-verify candidate content before finalization: {e}");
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
                        session_id.clone(),
                        "ERROR",
                        Some(detail.clone()),
                    )
                    .await?;
                    return Err(stage_fail_full(
                        FailureOutcome::Error,
                        Stage::Advisory,
                        detail,
                        ws,
                        validation_json,
                        evidence_tail,
                    ));
                }
            };
            if current != expected {
                let detail = format!(
                    "candidate content changed after advisory review (reviewed {expected}, current {current}); refusing stale advisory decision and not committing"
                );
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
                    Some(detail.clone()),
                )
                .await?;
                return Err(stage_fail_full(
                    FailureOutcome::Error,
                    Stage::Advisory,
                    detail,
                    ws,
                    validation_json,
                    evidence_tail,
                ));
            }
        }
        let message = format!("factory({}): {}", task.id, task.title);
        let commit = match self.git.commit_all(&ws.worktree, &message, &lock).await {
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
        if self.task_stopped(task).await? {
            return Ok(());
        }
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
        if self.task_stopped(task).await? {
            return Ok(());
        }

        let evidence = TaskEvidence {
            branch: Some(ws.branch.clone()),
            commit: Some(commit.clone()),
            workspace_path: Some(ws.dir.display().to_string()),
            validation_json,
            executor_output_tail: evidence_tail,
        };
        // Drain earlier events before storage assigns the final sequence.
        // Never enqueue success separately from the ownership-checked commit.
        reporter.finish().await.map_err(|e| PipelineFailure::Setup {
            stage: Stage::Execution,
            detail: format!("task log persistence failed: {e}"),
        })?;
        let mut payload_json = serde_json::json!({
            "outcome": "SUCCEEDED",
            "state": "completed",
            "branch": &ws.branch,
            "commit": &commit,
        });
        if !warnings.is_empty() {
            payload_json["advisory_warnings"] = serde_json::json!(warnings);
        }
        let payload = reporter.redact_value(&payload_json);
        let finalized = self
            .store
            .finish_success_owned(&task.id, task.claim_generation, &evidence, attempt, payload)
            .await?;
        if finalized == FinalizationOutcome::Rejected {
            // Ownership was lost before finalization: no delivered event,
            // TaskFinished success log, worktree removal, branch mutation,
            // success message or notification.
            tracing::info!(
                "task {} success finalization rejected; skipping delivery effects",
                task.id
            );
            return Ok(());
        }
        let delivered = self
            .store
            .record_event_owned(
                &task.id,
                task.claim_generation,
                "delivered",
                &format!("branch {} commit {}", ws.branch, commit),
            )
            .await?;
        if !delivered {
            tracing::warn!(
                "task {} delivered event rejected after finalization; skipping workspace cleanup",
                task.id
            );
            return Ok(());
        }
        // Remove the worktree only after ownership-confirmed finalization so
        // a stale pipeline cannot delete a newer execution's workspace (R8).
        if let Err(e) = self.git.remove_worktree(repo, &ws.worktree, &lock).await {
            tracing::warn!("worktree removal failed for {}: {e}", task.id);
            let recorded = self
                .store
                .record_event_owned(
                    &task.id,
                    task.claim_generation,
                    "worktree_removal_failed",
                    &e.to_string(),
                )
                .await
                .map_err(|e| PipelineFailure::Setup {
                    stage: Stage::WorkspaceCreation,
                    detail: e.to_string(),
                })?;
            if !recorded {
                tracing::warn!(
                    "task {} worktree removal failure event rejected",
                    task.id
                );
            }
        }
        tracing::info!(
            "task {} SUCCEEDED on branch {} ({})",
            task.id,
            ws.branch,
            commit
        );
        Ok(())
    }
}

fn session_backend_fingerprint(executor: &ExecutorSection) -> String {
    let mut material = String::new();
    material.push_str(executor.command.trim_end());
    material.push('\0');
    material.push_str(executor.session.start_args());
    material.push('\0');
    material.push_str(executor.session.resume_args());
    material.push('\0');
    for (key, value) in &executor.env {
        material.push_str(key);
        material.push('=');
        material.push_str(value);
        material.push('\0');
    }
    format!("{:016x}", fnv1a64(material.as_bytes()))
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn latest_session_backend(events: &[crate::storage::TaskEvent]) -> Option<String> {
    events
        .iter()
        .rev()
        .find(|event| event.kind == "session_backend")
        .and_then(|event| event.detail.as_deref())
        .and_then(|detail| {
            detail
                .split_whitespace()
                .find_map(|part| part.strip_prefix("backend="))
                .map(str::to_string)
        })
}

fn classify_executor_error(e: &FactoryError) -> (Stage, String) {
    match e {
        FactoryError::ExecutorStartup { .. }
        | FactoryError::Secret(_)
        | FactoryError::InvalidConfig { .. } => {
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


