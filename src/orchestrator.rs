use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::{ExecutorCatalog, ExecutorSection, ProjectConfig};
use crate::error::{FactoryError, Result};
use crate::executor::{
    build_executor_prompt, build_follow_up_prompt, build_repair_prompt, ExecutionOutcome,
    ExecutionRequest, Executor, SessionRequest,
};
use crate::git::Git;
use crate::log_event::LogKind;
use crate::log_reporter::LogReporter;
use crate::storage::{
    now_iso, FinalizationOutcome, NewAttempt, Store, TaskEvidence, TaskRecord,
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
        // Hold the per-task lock across the ownership check, commit, final
        // evidence and worktree cleanup so owner pause/resume/discard and a
        // newer execution serialize with this destructive workspace path.
        // Lock acquisition also refuses transfer while an older Git
        // mutation process tree still holds the per-task mutation witness.
        let lock = TaskLock::acquire(&task.id).await?;
        if self.task_stopped(task).await? {
            return Ok(());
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
        let payload = reporter.redact_value(&serde_json::json!({
            "outcome": "SUCCEEDED",
            "state": "completed",
            "branch": &ws.branch,
            "commit": &commit,
        }));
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


