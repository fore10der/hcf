use thiserror::Error;

pub type Result<T> = std::result::Result<T, FactoryError>;

#[derive(Error, Debug)]
pub enum FactoryError {
    #[error("{0}")]
    User(String),

    #[error("unknown project '{name}'; registered projects: {}", if available.is_empty() { "none".to_string() } else { available.join(", ") })]
    UnknownProject { name: String, available: Vec<String> },

    #[error("unknown executor alias '{alias}' for project '{project}'; available executors: {}", if available.is_empty() { "none".to_string() } else { available.join(", ") })]
    UnknownExecutor {
        alias: String,
        project: String,
        available: Vec<String>,
        default: Option<String>,
    },

    #[error("unknown task '{0}'")]
    UnknownTask(String),

    #[error("executor startup failed for command '{command}': {message}")]
    ExecutorStartup { command: String, message: String },

    #[error("executor session error: {0}")]
    Session(String),

    #[error("sandbox enforcement unavailable: {message}")]
    SandboxUnavailable { message: String },

    #[error("secret injection failed: {0}")]
    Secret(String),

    #[error("unsupported operation '{name}'; supported operations: {}", supported.join(", "))]
    UnsupportedOperation { name: String, supported: Vec<String> },

    #[error("cannot withdraw task {task} in state {state}: withdrawal is only allowed while queued or blocked")]
    WithdrawRejected { task: String, state: String },

    #[error("invalid configuration in {path}: {message}")]
    InvalidConfig { path: String, message: String },

    #[error("git command failed: {args}\n{stderr}")]
    Git { args: String, stderr: String },

    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Db(#[from] sqlx::Error),

    #[error(transparent)]
    Other(#[from] anyhow::Error),

    #[error("cannot {action} task {task} in state {state}: {reason}")]
    TaskActionRejected {
        action: String,
        task: String,
        state: String,
        reason: String,
    },

    #[error("task {task} changed concurrently (expected {expected}); {action} did not apply")]
    TaskConflict {
        action: String,
        task: String,
        expected: String,
    },
}

impl FactoryError {
    pub fn user(msg: impl Into<String>) -> Self {
        FactoryError::User(msg.into())
    }
}
