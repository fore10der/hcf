//! Owner-driven task lifecycle operations: pause, resume, retry, discard.
//!
//! All four are CLI-initiated; the worker keeps executing everything. Pause
//! stops active execution and parks the task; resume/retry re-queue it onto
//! its existing workspace; discard tears down Git resources first and only
//! then deletes the task row (no retained discarded state).
//!
//! Telegram: pause/resume/retry enqueue success notifications through the
//! transactional outbox and best-effort failure alerts; discard never
//! notifies (success, failure and cancellation are CLI + local log only).

use std::path::Path;

use crate::config::{ExecutorCatalog, ProjectConfig};
use crate::error::{FactoryError, Result};
use crate::git::Git;
use crate::orchestrator::TaskWorkspace;
use crate::paths;
use crate::storage::{now_iso, Store, TaskRecord};
use crate::task::TaskState;
use crate::task_lock::TaskLock;

/// Append one line to the durable lifecycle log (`$FACTORY_HOME/logs/
/// lifecycle.log`). The file lives outside the database, so discard
/// entries survive the task row deletion.
pub fn log_transition(task_id: &str, transition: &str, detail: &str) -> Result<()> {
    let path = paths::lifecycle_log_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    // One write_all so concurrent lifecycle commands never interleave
    // mid-line (writeln! would write each format piece separately).
    file.write_all(format!("{} {} {} {}\n", now_iso(), task_id, transition, detail).as_bytes())?;
    Ok(())
}

/// Pause a queued or running task.
///
/// Running tasks keep their workspace, branch, commits and uncommitted
/// changes; the active executor process group is terminated gracefully so
/// the worker releases its single execution slot. The paused state is
/// persisted, so the scheduler keeps skipping the task across factory or
/// machine restarts.
pub async fn pause(store: &Store, id: &str) -> Result<TaskRecord> {
    let _lock = TaskLock::acquire(id).await?;
    let task = store
        .get_task(id)
        .await?
        .ok_or_else(|| FactoryError::UnknownTask(id.to_string()))?;
    let was_running = matches!(task.state, TaskState::Running | TaskState::Validating);
    let from = task.state;
    let record = match store.pause_task(id, Some("paused by owner")).await {
        Ok(record) => record,
        Err(e) => {
            alert_failure(store.clone(), &task, "pause", &e).await;
            return Err(e);
        }
    };
    if was_running {
        // The DB flip happened first, so the worker skips its failure
        // finalization for this task and simply releases capacity. Holding
        // the per-task lock until the process group is gone keeps resume or
        // a new claim from transferring the workspace while the old
        // executor may still be exiting; the executor itself never holds
        // this lock, so this cannot deadlock its cancellation.
        stop_executor(id);
    }
    log_transition(id, "paused", &format!("{} -> paused", from.as_str()))?;
    Ok(record)
}

/// Resume a paused task: back to queued on the same workspace.
pub async fn resume(store: &Store, id: &str) -> Result<TaskRecord> {
    let _lock = TaskLock::acquire(id).await?;
    let task = store
        .get_task(id)
        .await?
        .ok_or_else(|| FactoryError::UnknownTask(id.to_string()))?;
    let record = match store.resume_task(id, Some("resumed by owner")).await {
        Ok(record) => record,
        Err(e) => {
            alert_failure(store.clone(), &task, "resume", &e).await;
            return Err(e);
        }
    };
    log_transition(id, "resumed", "paused -> queued")?;
    Ok(record)
}

/// Retry a failed task: back to queued on the same branch, with the stale
/// attempt results cleared. Workspace recovery (dirty worktree reuse,
/// recreation from the branch, or fresh initialization) is shared with
/// resume through the orchestrator.
pub async fn retry(store: &Store, id: &str) -> Result<TaskRecord> {
    let _lock = TaskLock::acquire(id).await?;
    let task = store
        .get_task(id)
        .await?
        .ok_or_else(|| FactoryError::UnknownTask(id.to_string()))?;
    let record = match store.retry_task(id, Some("retried by owner")).await {
        Ok(record) => record,
        Err(e) => {
            alert_failure(store.clone(), &task, "retry", &e).await;
            return Err(e);
        }
    };
    // A manual retry starts a fresh executor session while preserving the
    // working copy (the branch and worktree are untouched). Remove the old
    // dedicated session storage if present.
    if let Some(ws) = task.workspace_path.as_deref() {
        let session_dir = Path::new(ws).join("session");
        if session_dir.exists() {
            let _ = std::fs::remove_dir_all(&session_dir);
        }
    }
    log_transition(id, "retried", "failed -> queued")?;
    Ok(record)
}

/// Skip a failed task: explicitly bypass its failure and release its direct
/// successor while keeping the failure attempts and events intact.
pub async fn skip(store: &Store, id: &str) -> Result<TaskRecord> {
    let _lock = TaskLock::acquire(id).await?;
    let task = store
        .get_task(id)
        .await?
        .ok_or_else(|| FactoryError::UnknownTask(id.to_string()))?;
    let record = match store.skip_failed_task(id, Some("skipped by owner")).await {
        Ok(record) => record,
        Err(e) => {
            alert_failure(store.clone(), &task, "skip", &e).await;
            return Err(e);
        }
    };
    log_transition(id, "skipped", "failed -> skipped")?;
    Ok(record)
}

/// Cancel all pending downstream tasks in the chain of `id`. Running tasks
/// are never interrupted and completed history is preserved.
pub async fn cancel_remaining(store: &Store, id: &str) -> Result<Vec<String>> {
    let _lock = TaskLock::acquire(id).await?;
    let task = store
        .get_task(id)
        .await?
        .ok_or_else(|| FactoryError::UnknownTask(id.to_string()))?;
    let cancelled = match store.cancel_downstream_tasks(id).await {
        Ok(cancelled) => cancelled,
        Err(e) => {
            alert_failure(store.clone(), &task, "cancel_remaining", &e).await;
            return Err(e);
        }
    };
    for cid in &cancelled {
        log_transition(cid, "cancelled", &format!("cancelled downstream of {}", task.id))?;
    }
    Ok(cancelled)
}

/// Insert a corrective task on the same branch immediately before a failed
/// task. The corrective task runs while the failed task stays failed; once
/// it succeeds, the failed task may be retried without releasing downstream
/// tasks early.
pub async fn insert_fix(
    store: &Store,
    failed_id: &str,
    title: &str,
    specification: &str,
) -> Result<TaskRecord> {
    let task = store
        .get_task(failed_id)
        .await?
        .ok_or_else(|| FactoryError::UnknownTask(failed_id.to_string()))?;
    let title = title.trim().to_string();
    if title.is_empty() {
        return Err(FactoryError::user("task title must not be empty"));
    }
    if specification.trim().is_empty() {
        return Err(FactoryError::user("specification must not be empty"));
    }
    let executor_alias = match store.get_project(&task.project_id).await? {
        Some(project) => {
            let repo = Path::new(&project.repo_path);
            let config_path = ProjectConfig::config_path(repo);
            if config_path.exists() {
                let config = ProjectConfig::load(repo)?;
                let machine = store.load_machine_config()?;
                let catalog = ExecutorCatalog::new(&config, &machine)?;
                Some(catalog.resolve(None)?.alias)
            } else {
                None
            }
        }
        None => None,
    };
    let record = match store
        .insert_corrective_task_with_executor(
            failed_id,
            &title,
            specification,
            executor_alias.as_deref(),
        )
        .await
    {
        Ok(record) => record,
        Err(e) => {
            alert_failure(store.clone(), &task, "insert_fix", &e).await;
            return Err(e);
        }
    };
    log_transition(
        failed_id,
        "corrective_inserted",
        &format!("corrective task {} on branch {}", record.id, record.branch.as_deref().unwrap_or("(inherited)")),
    )?;
    Ok(record)
}

/// Discard a task after explicit confirmation: stop active execution,
/// remove the task worktree (dirty changes included) and branch, then
/// transactionally delete notifications, events and the task itself.
///
/// Never sends Telegram notifications, including failures.
pub async fn discard(store: &Store, id: &str) -> Result<TaskRecord> {
    let lock = TaskLock::acquire(id).await?;
    let task = store
        .get_task(id)
        .await?
        .ok_or_else(|| FactoryError::UnknownTask(id.to_string()))?;
    let from = task.state;
    // Chain tasks share a retained branch and predecessor/successor links;
    // discarding one would delete the branch required by follow-ups or dangle
    // the chain. Standalone tasks keep the existing discard behavior.
    if let Some(pred) = task.depends_on.as_deref() {
        return Err(FactoryError::user(format!(
            "cannot discard task {id}: it is a follow-up of {pred}; branches and dependency chains are retained for follow-ups"
        )));
    }
    if !task.follow_ups.is_empty() {
        return Err(FactoryError::user(format!(
            "cannot discard task {id}: it has follow-up task(s) {}; branches and dependency chains are retained for follow-ups",
            task.follow_ups.join(", ")
        )));
    }
    if from == TaskState::Discarding {
        return Err(FactoryError::TaskActionRejected {
            action: "discard".to_string(),
            task: id.to_string(),
            state: from.as_str().to_string(),
            reason: "a discard is already in progress".to_string(),
        });
    }
    // Claim the task so a concurrent worker completion fails the discard
    // instead of deleting a freshly finished task's resources. The per-task
    // lock is held through Git teardown and deletion so a stale execution
    // cannot recreate the workspace after discard; acquiring it also waits
    // for any live Git mutation process tree left behind by abrupt worker
    // death before any persistent state changes.
    store.begin_discard(id, from).await?;

    if let Err(e) = discard_cleanup(store, &task, &lock).await {
        // Git cleanup failed before the DB deletion: restore the state.
        let _ = store.restore_state(id, from).await;
        log_transition(id, "discard_failed", &format!("{}: {e}", from.as_str()))?;
        return Err(e);
    }
    log_transition(id, "discarded", &format!("{} -> deleted", from.as_str()))?;
    Ok(task)
}

/// Git teardown + transactional DB deletion + local artifact cleanup.
async fn discard_cleanup(store: &Store, task: &TaskRecord, lock: &TaskLock) -> Result<()> {
    let git = Git::new();
    if task.state == TaskState::Running {
        stop_executor(&task.id);
    }
    if let Some(project) = store.get_project(&task.project_id).await? {
        let repo = Path::new(&project.repo_path);
        if let Some(branch) = task.branch.as_deref() {
            let worktree = TaskWorkspace::new(&project.id, &task.id, &task.title)?.worktree;
            if git.worktree_registered(repo, &worktree).await? {
                git.remove_worktree(repo, &worktree, lock).await?;
            } else if worktree.exists() {
                std::fs::remove_dir_all(&worktree)?;
                git.prune_worktrees(repo, lock).await?;
            }
            if git.branch_exists(repo, branch).await? {
                git.delete_branch(repo, branch, lock).await?;
            }
        }
    }
    // Transactional DB deletion after all Git cleanup.
    store.delete_task(&task.id).await?;
    // Factory-owned local files for the task (execution log, pid file and
    // the workspace directory holding specification.md).
    let _ = std::fs::remove_file(paths::task_log_path(&task.id)?);
    let _ = std::fs::remove_file(paths::task_pid_path(&task.id)?);
    if let Ok(meta) = paths::task_pid_meta_path(&task.id) {
        let _ = std::fs::remove_file(meta);
    }
    if let Some(dir) = task.workspace_path.as_deref() {
        let _ = std::fs::remove_dir_all(dir);
    }
    Ok(())
}

/// Parse a pid file strictly. Only a positive decimal pid greater than 1 is
/// accepted; malformed, zero, negative, init and overflowing values are
/// rejected before any signal is sent.
pub(crate) fn parse_pid_file(text: &str) -> Option<i32> {
    let trimmed = text.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let pid: i32 = trimmed.parse().ok()?;
    (pid > 1).then_some(pid)
}

/// Terminate the executor process group of a running task, gracefully
/// first (SIGTERM), then forcibly (SIGKILL). Best effort: a missing pid
/// file means no active execution.
///
/// PID files are validated strictly and only process groups created for the
/// task are signalled. An individual process is never signalled merely
/// because its pid matches a stored value. Both signals require the live
/// lock owner, and escalation also requires the original metadata inode.
pub fn stop_executor(task_id: &str) {
    use crate::executor_group::{same_file, verified};
    use std::os::unix::fs::{FileExt, OpenOptionsExt};
    let (Ok(pid_path), Ok(meta)) = (
        paths::task_pid_path(task_id),
        paths::task_pid_meta_path(task_id),
    ) else {
        return;
    };
    let Ok(file) = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&pid_path)
    else {
        return;
    };
    let current = || {
        if !same_file(&file, &pid_path) {
            return None;
        }
        let mut bytes = [0; 33];
        let n = file.read_at(&mut bytes, 0).ok()?;
        if n == bytes.len() {
            return None;
        }
        let pid = parse_pid_file(std::str::from_utf8(&bytes[..n]).ok()?)?;
        if pid == std::process::id() as i32 || pid == unsafe { libc::getpgrp() } {
            return None;
        }
        Some((pid, verified(pid, &meta)?))
    };
    if let Some((pid, identity)) = current() {
        unsafe { libc::kill(-pid, libc::SIGTERM) };
        for _ in 0..20 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if !same_file(&identity, &meta) || !same_file(&file, &pid_path) {
                break;
            }
        }
        if matches!(current(), Some((p, _)) if p == pid) && same_file(&identity, &meta) {
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
    if same_file(&file, &pid_path) {
        let _ = std::fs::remove_file(pid_path);
        let _ = std::fs::remove_file(meta);
    }
}

/// Best-effort Telegram alert for a failed lifecycle action plus a local
/// error log entry; delivery failures never block the operation.
async fn alert_failure(store: Store, task: &TaskRecord, action: &str, error: &FactoryError) {
    tracing::error!("task {} {action} failed: {error}", task.id);
    let event = format!("{action}_failed");
    let message = format!(
        "❌ Task {action} failed\n\nProject: {}\nTask: {} — {}\nReason: {}",
        task.project_id, task.id, task.title, error
    );
    if let Err(e) = store.enqueue_alert(&task.id, &event, &message).await {
        tracing::warn!("cannot enqueue {action} failure alert: {e}");
    }
}

/// The discard confirmation prompt: identifies the task title and ID,
/// warns of permanent loss, and asks with `Confirm discard? [y/N]: `.
pub fn discard_prompt(task: &TaskRecord) -> String {
    let mut lines = vec![format!(
        "task {} — \"{}\" (project {})",
        task.id, task.title, task.project_id
    )];
    lines.push(String::from(
        "Discarding permanently deletes the task history, its branch, the task worktree",
    ));
    if let Some(branch) = task.branch.as_deref() {
        lines.push(format!("  branch:    {branch}"));
    }
    if let Some(worktree) = workspace_display(task) {
        lines.push(format!("  worktree:  {worktree}"));
    }
    lines.push(String::from(
        "and all uncommitted changes. This cannot be undone.",
    ));
    lines.push("Confirm discard? [y/N]: ".to_string());
    lines.join("\n")
}

fn workspace_display(task: &TaskRecord) -> Option<String> {
    task.workspace_path
        .as_deref()
        .map(|dir| Path::new(dir).join("worktree").display().to_string())
}
