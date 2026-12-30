//! Code Factory: from feature discussion to unattended implementation.
//!
//! Modular monolith shared by the `factory` CLI, the stdio MCP server and
//! the background worker. Task lifecycle (storage + orchestrator) is
//! independent of transport (cli/mcp) and of the executor implementation
//! (executor trait), per R3.
pub mod cli;
pub mod config;
pub mod advisor;
pub mod advisory;
pub mod config_migrate;
pub mod error;
pub mod executor;
mod executor_group;
pub mod git;
pub mod log_adapters;
pub mod log_event;
pub mod log_reporter;
pub mod mcp;
pub mod lifecycle;
pub mod notifications;
pub mod orchestrator;
pub mod panic_guard;
pub mod paths;
pub mod projects;
pub mod sandbox;
pub mod secrets;
pub mod service;
pub mod storage;
pub mod task;
pub mod task_lock;
pub mod task_log;
pub mod validation;
pub mod worker;

pub use error::{FactoryError, Result};
