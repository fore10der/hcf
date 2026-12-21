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

use crate::error::{FactoryError, Result};
use crate::git::Git;
use crate::orchestrator::TaskWorkspace;
use crate::paths;
use crate::storage::{now_iso, Store, TaskRecord};
use crate::task::TaskState;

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
        // finalization for this task and simply releases capacity.
        stop_executor(id);
    }
    log_transition(id, "paused", &format!("{} -> paused", from.as_str()))?;
    Ok(record)
}

/// Resume a paused task: back to queued on the same workspace.
pub async fn resume(store: &Store, id: &str) -> Result<TaskRecord> {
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

/// Discard a task after explicit confirmation: stop active execution,
/// remove the task worktree (dirty changes included) and branch, then
/// transactionally delete notifications, events and the task itself.
///
/// Never sends Telegram notifications, including failures.
pub async fn discard(store: &Store, id: &str) -> Result<TaskRecord> {
    let task = store
        .get_task(id)
        .await?
        .ok_or_else(|| FactoryError::UnknownTask(id.to_string()))?;
    let from = task.state;
    if from == TaskState::Discarding {
        return Err(FactoryError::TaskActionRejected {
            action: "discard".to_string(),
            task: id.to_string(),
            state: from.as_str().to_string(),
            reason: "a discard is already in progress".to_string(),
        });
    }
    // Claim the task so a concurrent worker completion fails the discard
    // instead of deleting a freshly finished task's resources.
    store.begin_discard(id, from).await?;

    if let Err(e) = discard_cleanup(store, &task).await {
        // Git cleanup failed before the DB deletion: restore the state.
        let _ = store.restore_state(id, from).await;
        log_transition(id, "discard_failed", &format!("{}: {e}", from.as_str()))?;
        return Err(e);
    }
    log_transition(id, "discarded", &format!("{} -> deleted", from.as_str()))?;
    Ok(task)
}

/// Git teardown + transactional DB deletion + local artifact cleanup.
async fn discard_cleanup(store: &Store, task: &TaskRecord) -> Result<()> {
    let git = Git::new();
    if task.state == TaskState::Running {
        stop_executor(&task.id);
    }
    if let Some(project) = store.get_project(&task.project_id).await? {
        let repo = Path::new(&project.repo_path);
        if let Some(branch) = task.branch.as_deref() {
            let worktree = TaskWorkspace::new(&project.id, &task.id, &task.title)?.worktree;
            if git.worktree_registered(repo, &worktree).await? {
                git.remove_worktree(repo, &worktree).await?;
            } else if worktree.exists() {
                std::fs::remove_dir_all(&worktree)?;
                git.prune_worktrees(repo).await?;
            }
            if git.branch_exists(repo, branch).await? {
                git.delete_branch(repo, branch).await?;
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

/// Parse the optional pid identity sidecar: `<pid> <start_ticks>`.
pub(crate) fn parse_pid_metadata(text: &str) -> Option<(i32, u64)> {
    let mut parts = text.split_whitespace();
    let pid = parse_pid_file(parts.next()?)?;
    let ticks_text = parts.next()?;
    if parts.next().is_some() || !ticks_text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ticks: u64 = ticks_text.parse().ok()?;
    Some((pid, ticks))
}

/// Process start time in clock ticks since boot, used to distinguish a live
/// process from a stale pid reused by an unrelated process.
#[cfg(target_os = "linux")]
pub(crate) fn process_start_ticks(pid: i32) -> Option<u64> {
    if pid <= 1 {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let idx = stat.rfind(") ")?;
    let rest = &stat[idx + 2..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn process_start_ticks(_pid: i32) -> Option<u64> {
    None
}

fn group_exists(pid: i32) -> bool {
    unsafe { libc::kill(-pid, 0) == 0 }
}

fn remove_pid_files(pid_path: &Path, meta_path: Option<&Path>) {
    let _ = std::fs::remove_file(pid_path);
    if let Some(meta_path) = meta_path {
        let _ = std::fs::remove_file(meta_path);
    }
}

/// Terminate the executor process group of a running task, gracefully
/// first (SIGTERM), then forcibly (SIGKILL). Best effort: a missing pid
/// file means no active execution.
///
/// PID files are validated strictly and only process groups created for the
/// task are signalled. An individual process is never signalled merely
/// because its pid matches a stored value. When identity metadata is present
/// (written by the executor), a start-time mismatch marks the pid file stale
/// and prevents killing a process that reused the pid.
pub fn stop_executor(task_id: &str) {
    let Ok(pid_path) = paths::task_pid_path(task_id) else {
        return;
    };
    let meta_path = paths::task_pid_meta_path(task_id).ok();
    let Ok(text) = std::fs::read_to_string(&pid_path) else {
        if let Some(meta) = meta_path.as_deref() {
            let _ = std::fs::remove_file(meta);
        }
        return;
    };
    let Some(pid) = parse_pid_file(&text) else {
        remove_pid_files(&pid_path, meta_path.as_deref());
        return;
    };
    let own_pid = std::process::id() as i32;
    let own_group = unsafe { libc::getpgrp() };
    if pid == own_pid || pid == own_group {
        // Never signal the caller's own process or process group.
        remove_pid_files(&pid_path, meta_path.as_deref());
        return;
    }
    if let Some(meta) = meta_path.as_deref() {
        match std::fs::read_to_string(meta) {
            Ok(meta_text) => match parse_pid_metadata(&meta_text) {
                Some((meta_pid, recorded_ticks)) if meta_pid == pid => {
                    if let Some(current_ticks) = process_start_ticks(pid) {
                        if current_ticks != recorded_ticks {
                            // The pid was reused by an unrelated process.
                            remove_pid_files(&pid_path, Some(meta));
                            return;
                        }
                    }
                }
                _ => {
                    remove_pid_files(&pid_path, Some(meta));
                    return;
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                // Unreadable identity metadata: fail closed without signalling.
                remove_pid_files(&pid_path, Some(meta));
                return;
            }
        }
    }
    if !group_exists(pid) {
        // Stale pid file: no managed process group exists for this pid.
        remove_pid_files(&pid_path, meta_path.as_deref());
        return;
    }
    // The executor runs as its own process group leader (R30). Signal the
    // whole group, and escalate to SIGKILL if any group member survives even
    // when the leader itself has already exited and been reaped.
    unsafe { libc::kill(-pid, libc::SIGTERM) };
    let mut remaining = true;
    for _ in 0..20 {
        if !group_exists(pid) {
            remaining = false;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if remaining {
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    remove_pid_files(&pid_path, meta_path.as_deref());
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
