use serde::{Deserialize, Serialize};

use crate::error::{FactoryError, Result};

/// Persistent task states (R19).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    /// Owner-paused: skipped by the scheduler until resumed.
    Paused,
    /// Transient marker while a discard stops execution and cleans Git.
    Discarding,
    Queued,
    /// Waiting for a dependency in a linear follow-up chain to be satisfied.
    Blocked,
    Running,
    Validating,
    Completed,
    Failed,
    Withdrawn,
    /// Terminal marker reached after a result state has been fully recorded.
    Terminal,
}

/// Deterministic factory branch name for a task's repository branch.
pub fn task_branch_name(task_id: &str, title: &str) -> String {
    let slug = slug::slugify(title);
    let slug = if slug.is_empty() {
        "task".to_string()
    } else {
        slug
    };
    let slug: String = slug.chars().take(40).collect();
    let slug = slug.trim_matches('-');
    format!("factory/{task_id}-{slug}")
}

impl TaskState {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskState::Queued => "queued",
            TaskState::Blocked => "blocked",
            TaskState::Paused => "paused",
            TaskState::Running => "running",
            TaskState::Discarding => "discarding",
            TaskState::Validating => "validating",
            TaskState::Completed => "completed",
            TaskState::Failed => "failed",
            TaskState::Withdrawn => "withdrawn",
            TaskState::Terminal => "terminal",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "queued" => Ok(TaskState::Queued),
            "blocked" => Ok(TaskState::Blocked),
            "paused" => Ok(TaskState::Paused),
            "discarding" => Ok(TaskState::Discarding),
            "running" => Ok(TaskState::Running),
            "validating" => Ok(TaskState::Validating),
            "completed" => Ok(TaskState::Completed),
            "failed" => Ok(TaskState::Failed),
            "withdrawn" => Ok(TaskState::Withdrawn),
            "terminal" => Ok(TaskState::Terminal),
            other => Err(FactoryError::user(format!("unknown task state '{other}'"))),
        }
    }

    /// Allowed next states per the R19 transition table.
    pub fn allowed_next(self) -> &'static [TaskState] {
        match self {
            TaskState::Queued => &[TaskState::Running, TaskState::Withdrawn, TaskState::Paused],
            TaskState::Blocked => &[TaskState::Queued, TaskState::Withdrawn],
            TaskState::Running => &[TaskState::Validating, TaskState::Failed, TaskState::Paused],
            TaskState::Validating => &[
                TaskState::Running,
                TaskState::Completed,
                TaskState::Failed,
                TaskState::Paused,
            ],
            TaskState::Paused => &[TaskState::Queued],
            TaskState::Completed | TaskState::Withdrawn => &[TaskState::Terminal],
            TaskState::Failed => &[TaskState::Terminal, TaskState::Queued],
            TaskState::Terminal => &[],
            TaskState::Discarding => &[],
        }
    }

    pub fn can_transition(self, to: TaskState) -> bool {
        self.allowed_next().contains(&to)
    }

    /// States where a worker may claim the task.
    pub fn is_claimable(self) -> bool {
        matches!(self, TaskState::Queued)
    }

    /// Result states that transition to Terminal once final evidence is stored.
    pub fn is_result(self) -> bool {
        matches!(
            self,
            TaskState::Completed | TaskState::Failed | TaskState::Withdrawn
        )
    }
}

/// Execution stages whose failure marks the task failed (R34).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    WorkspaceCreation,
    ExecutorStartup,
    Execution,
    PermissionEnforcement,
    ExecutionTimeout,
    Session,
    Validation,
    Advisory,
    ChangeVerification,
    CommitCreation,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::WorkspaceCreation => "workspace_creation",
            Stage::ExecutorStartup => "executor_startup",
            Stage::Execution => "execution",
            Stage::PermissionEnforcement => "permission_enforcement",
            Stage::ExecutionTimeout => "execution_timeout",
            Stage::Session => "session",
            Stage::Validation => "validation",
            Stage::Advisory => "advisory",
            Stage::ChangeVerification => "change_verification",
            Stage::CommitCreation => "commit_creation",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "workspace_creation" => Some(Stage::WorkspaceCreation),
            "executor_startup" => Some(Stage::ExecutorStartup),
            "execution" => Some(Stage::Execution),
            "permission_enforcement" => Some(Stage::PermissionEnforcement),
            "execution_timeout" => Some(Stage::ExecutionTimeout),
            "session" => Some(Stage::Session),
            "validation" => Some(Stage::Validation),
            "advisory" => Some(Stage::Advisory),
            "change_verification" => Some(Stage::ChangeVerification),
            "commit_creation" => Some(Stage::CommitCreation),
            _ => None,
        }
    }
}

/// Validate a state transition, failing on anything outside the R19 table.
pub fn check_transition(from: TaskState, to: TaskState) -> Result<()> {
    if from.can_transition(to) {
        Ok(())
    } else {
        Err(FactoryError::user(format!(
            "invalid task state transition {} -> {}",
            from.as_str(),
            to.as_str()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transition_table() {
        assert!(TaskState::Queued.can_transition(TaskState::Running));
        assert!(TaskState::Queued.can_transition(TaskState::Withdrawn));
        assert!(!TaskState::Queued.can_transition(TaskState::Completed));
        assert!(TaskState::Blocked.can_transition(TaskState::Queued));
        assert!(TaskState::Blocked.can_transition(TaskState::Withdrawn));
        assert!(!TaskState::Blocked.can_transition(TaskState::Running));
        assert!(!TaskState::Queued.can_transition(TaskState::Blocked));
        assert!(TaskState::Running.can_transition(TaskState::Validating));
        assert!(TaskState::Running.can_transition(TaskState::Failed));
        assert!(TaskState::Queued.can_transition(TaskState::Paused));
        assert!(TaskState::Running.can_transition(TaskState::Paused));
        assert!(TaskState::Paused.can_transition(TaskState::Queued));
        assert!(!TaskState::Paused.can_transition(TaskState::Running));
        assert!(!TaskState::Completed.can_transition(TaskState::Paused));
        assert!(TaskState::Failed.can_transition(TaskState::Queued));
        assert!(!TaskState::Completed.can_transition(TaskState::Queued));
        assert!(TaskState::Discarding.allowed_next().is_empty());
        assert!(!TaskState::Running.can_transition(TaskState::Withdrawn));
        assert!(TaskState::Validating.can_transition(TaskState::Completed));
        assert!(TaskState::Validating.can_transition(TaskState::Failed));
        assert!(TaskState::Validating.can_transition(TaskState::Running));
        assert!(TaskState::Validating.can_transition(TaskState::Paused));
        assert!(TaskState::Completed.can_transition(TaskState::Terminal));
        assert!(TaskState::Failed.can_transition(TaskState::Terminal));
        assert!(TaskState::Withdrawn.can_transition(TaskState::Terminal));
        assert!(TaskState::Terminal.allowed_next().is_empty());
    }

    #[test]
    fn state_roundtrip() {
        for s in [
            TaskState::Queued,
            TaskState::Blocked,
            TaskState::Running,
            TaskState::Validating,
            TaskState::Completed,
            TaskState::Paused,
            TaskState::Discarding,
            TaskState::Failed,
            TaskState::Withdrawn,
            TaskState::Terminal,
        ] {
            assert_eq!(TaskState::parse(s.as_str()).unwrap(), s);
        }
    }

    #[test]
    fn historical_permission_enforcement_stage_remains_parseable() {
        assert_eq!(
            Stage::parse("permission_enforcement"),
            Some(Stage::PermissionEnforcement)
        );
        assert_eq!(
            serde_json::to_string(&Stage::PermissionEnforcement).unwrap(),
            "\"permission_enforcement\""
        );
        let legacy: Stage = serde_json::from_str("\"permission_enforcement\"").unwrap();
        assert_eq!(legacy, Stage::PermissionEnforcement);
    }
}
