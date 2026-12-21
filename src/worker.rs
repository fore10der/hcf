use std::sync::Arc;
use std::time::Duration;

use crate::orchestrator::Orchestrator;
use crate::task::TaskState;

/// Background worker: polls the inbox and executes claimed tasks one at a
/// time (R20-R23).
pub struct Worker {
    pub orchestrator: Orchestrator,
    pub poll_interval: Duration,
}

impl Worker {
    pub fn new(orchestrator: Orchestrator) -> Self {
        Self {
            orchestrator,
            poll_interval: Duration::from_secs(5),
        }
    }

    /// Run until cancelled. Reconciles interrupted executions from a
    /// previous worker before claiming new tasks (R23).
    pub async fn run(
        self,
        mut shutdown: tokio::sync::broadcast::Receiver<()>,
    ) -> anyhow::Result<()> {
        let store = self.orchestrator.store.clone();
        let interrupted = store.reconcile_interrupted().await?;
        for t in interrupted {
            tracing::warn!(
                "task {} was interrupted by a previous worker shutdown; marked failed",
                t.id
            );
        }
        let notification_config = match crate::secrets::MachineConfig::load() {
            Ok(config) => config,
            Err(e) => {
                tracing::warn!("cannot load notification configuration: {e}");
                crate::secrets::MachineConfig::default()
            }
        };
        if notification_config.notifications.telegram.enabled {
            let dispatch_shutdown = shutdown.resubscribe();
            let dispatcher = crate::notifications::Dispatcher::new(store.clone());
            tokio::spawn(async move {
                if let Err(e) = dispatcher.run(dispatch_shutdown).await {
                    tracing::error!("notification dispatcher stopped: {e}");
                }
            });
        }
        tracing::info!(
            "worker started (poll interval {}s)",
            self.poll_interval.as_secs()
        );
        loop {
            // Idle polling performs only a DB claim query (R22): when no
            // queued task exists nothing is launched.
            match store.claim_next_task().await? {
                Some(task) => {
                    tracing::info!("claimed task {} for project {}", task.id, task.project_id);
                    // One task at a time: the loop body is sequential, so
                    // subsequent tasks stay queued until this one finishes
                    // (R21). Failures never break the loop (R34).
                    let task_future = self.orchestrator.run_task(task.clone());
                    tokio::pin!(task_future);
                    let result = tokio::select! {
                        biased;
                        result = &mut task_future => result,
                        _ = shutdown.recv() => {
                            tracing::info!(
                                "worker shutting down; stopping active executor for task {}",
                                task.id
                            );
                            // Terminate the managed executor process group
                            // (and its descendants); the task stays running
                            // and is reconciled as interrupted on next start.
                            crate::lifecycle::stop_executor(&task.id);
                            return Ok(());
                        }
                    };
                    if let Err(e) = result {
                        tracing::error!("task {} storage error: {e}", task.id);
                        // Defensive: force a terminal record so the task
                        // cannot be silently re-claimed.
                        let detail = format!("worker error: {e}");
                        let _ = store
                            .finish(
                                &task.id,
                                TaskState::Failed,
                                Some("failed"),
                                Some((crate::task::Stage::Execution, &detail)),
                                None,
                            )
                            .await;
                    }
                }
                None => {
                    // Idle: wait for the next interval or shutdown.
                    tokio::select! {
                        _ = tokio::time::sleep(self.poll_interval) => {}
                        _ = shutdown.recv() => {
                            tracing::info!("worker shutting down");
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
}

/// Build the orchestrator with the default command executor.
pub fn default_orchestrator(store: crate::storage::Store) -> Orchestrator {
    Orchestrator::new(
        store,
        crate::git::Git::new(),
        Arc::new(crate::executor::CommandExecutor::new()),
    )
}
