use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinSet;

use crate::orchestrator::Orchestrator;
use crate::task::TaskState;

/// Background worker: polls the inbox and executes claimed tasks
/// concurrently, up to `max_concurrent_tasks` at a time (R20-R23).
pub struct Worker {
    pub orchestrator: Orchestrator,
    pub poll_interval: Duration,
    /// Maximum tasks active at the same time across all projects
    /// (`[worker] max_concurrent_tasks`; 1 keeps sequential execution).
    pub max_concurrent_tasks: u32,
}

impl Worker {
    pub fn new(orchestrator: Orchestrator) -> Self {
        Self {
            orchestrator,
            poll_interval: Duration::from_secs(5),
            max_concurrent_tasks: 1,
        }
    }

    /// Run until cancelled. Reconciles interrupted executions from a
    /// previous worker before claiming new tasks (R23). Slots fill in FIFO
    /// order; each slot is held until the task's whole pipeline (executor,
    /// validation, repairs) finishes.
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
        let limit = self.max_concurrent_tasks.max(1) as usize;
        tracing::info!(
            "worker started (poll interval {}s, max {} concurrent task(s))",
            self.poll_interval.as_secs(),
            limit
        );
        let poll_interval = self.poll_interval;
        let orchestrator = Arc::new(self.orchestrator);
        let mut active: JoinSet<(String, crate::error::Result<()>)> = JoinSet::new();
        // Slots are held by the JoinSet itself: `len()` is the exact number of
        // pipelines still occupying a slot.
        loop {
            // Fill free slots with the oldest queued tasks (R21): claiming
            // stays atomic (`UPDATE ... WHERE state='queued'`), so a task
            // never runs twice even with several free slots.
            while active.len() < limit {
                match store.claim_next_task().await? {
                    Some(task) => {
                        tracing::info!(
                            "claimed task {} for project {}",
                            task.id,
                            task.project_id
                        );
                        let orchestrator = orchestrator.clone();
                        active.spawn(async move {
                            let id = task.id.clone();
                            let result = orchestrator.run_task(task).await;
                            (id, result)
                        });
                    }
                    None => break,
                }
            }
            if active.is_empty() {
                // Idle: wait for the next interval or shutdown.
                tokio::select! {
                    _ = tokio::time::sleep(poll_interval) => {}
                    _ = shutdown.recv() => {
                        tracing::info!("worker shutting down");
                        return Ok(());
                    }
                }
                continue;
            }
            tokio::select! {
                biased;
                _ = shutdown.recv() => {
                    tracing::info!(
                        "worker shutting down; stopping {} active executor(s)",
                        active.len()
                    );
                    // Abandon every running pipeline *before* signalling its
                    // process: dropping a future at its current await point
                    // (executor `child.wait()` or validation output collection)
                    // cancels the task without finalizing it, so the row stays
                    // running/validating and the next worker start reconciles it
                    // as interrupted (R6). Signalling first would let the
                    // pipeline observe the exit and record a terminal failure.
                    // The drops themselves tear down the managed process groups:
                    // `ExecutorGroup::Drop` and the validation
                    // `ProcessGroupGuard` SIGKILL each group and its descendants,
                    // `kill_on_drop` reaps the leaders, so no executor outlives
                    // shutdown.
                    active.abort_all();
                    while active.join_next().await.is_some() {}
                    return Ok(());
                }
                Some(completed) = active.join_next() => {
                    match completed {
                        Ok((_, Ok(()))) => {}
                        Ok((id, Err(e))) => {
                            tracing::error!("task {} storage error: {e}", id);
                            // Defensive: force a terminal record so the task
                            // cannot be silently re-claimed. Failures never
                            // break the loop (R34).
                            let detail = format!("worker error: {e}");
                            let _ = store
                                .finish(
                                    &id,
                                    TaskState::Failed,
                                    Some("failed"),
                                    Some((crate::task::Stage::Execution, &detail)),
                                    None,
                                )
                                .await;
                        }
                        Err(join_err) => {
                            // A task pipeline panicked; without its id the
                            // record cannot be finalized here, so surface it
                            // like the previous sequential behavior did.
                            return Err(join_err.into());
                        }
                    }
                }
                // Capacity may exist while tasks run: re-check the queue on
                // the poll interval so new submissions start immediately.
                _ = tokio::time::sleep(poll_interval) => {}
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
