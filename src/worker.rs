use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::{Id as TokioTaskId, JoinSet};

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
        // Runtime consumer: the startup-only [worker] section was validated
        // by the CLI before constructing this worker; the dispatcher must
        // not fail on a concurrency value edited later (R10).
        let notification_config = match crate::secrets::MachineConfig::load_runtime() {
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
        // Panic identity: `JoinError` only carries the tokio task id, so map
        // it to the factory task id at spawn time (R22).
        let mut pipeline_ids: HashMap<TokioTaskId, String> = HashMap::new();
        let mut shutting_down = false;
        let mut claim_backoff = Duration::from_millis(100);
        loop {
            // Fill free slots with the oldest queued tasks (R21): claiming
            // stays atomic (`UPDATE ... WHERE state='queued'`), so a task
            // never runs twice even with several free slots. Once shutdown
            // has been observed no further claim starts (R6).
            while !shutting_down && active.len() < limit {
                if shutdown.try_recv().is_ok() {
                    shutting_down = true;
                    break;
                }
                match store.claim_next_task().await {
                    Ok(Some(task)) => {
                        claim_backoff = Duration::from_millis(100);
                        // A shutdown signal that arrived while the claim was
                        // in flight must not start a new pipeline. The claim
                        // already committed, so the row stays `running` and
                        // the next worker start reconciles it as interrupted
                        // instead of it being silently stranded.
                        if shutdown.try_recv().is_ok() {
                            shutting_down = true;
                            tracing::info!(
                                "task {} claimed during shutdown; leaving it for interrupted reconciliation",
                                task.id
                            );
                            break;
                        }
                        tracing::info!(
                            "claimed task {} for project {}",
                            task.id,
                            task.project_id
                        );
                        let orchestrator = orchestrator.clone();
                        let id = task.id.clone();
                        let mapped_id = id.clone();
                        let handle = active.spawn(async move {
                            let result = orchestrator.run_task(task).await;
                            (id, result)
                        });
                        pipeline_ids.insert(handle.id(), mapped_id);
                    }
                    Ok(None) => break,
                    // A transient storage failure while claiming must not
                    // terminate the worker or abort active pipelines: log it,
                    // back off (bounded by the poll interval) and re-check
                    // the queue on the next loop pass (R9).
                    Err(e) => {
                        tracing::warn!(
                            "task claim failed: {e}; retrying in {} ms",
                            claim_backoff.as_millis()
                        );
                        let delay = claim_backoff;
                        claim_backoff = (claim_backoff * 2).min(poll_interval);
                        tokio::select! {
                            _ = tokio::time::sleep(delay) => {}
                            _ = shutdown.recv() => shutting_down = true,
                        }
                        break;
                    }
                }
            }
            if active.is_empty() {
                if shutting_down {
                    tracing::info!("worker shutting down");
                    return Ok(());
                }
                // Idle: wait for the next interval or shutdown.
                tokio::select! {
                    _ = tokio::time::sleep(poll_interval) => {}
                    _ = shutdown.recv() => shutting_down = true,
                }
                continue;
            }
            if shutting_down {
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
                while let Some(completed) = active.join_next().await {
                    if let Err(join_err) = completed {
                        // Cancellation is the expected outcome; a pipeline
                        // that panicked concurrently still gets recorded.
                        if !join_err.is_cancelled() {
                            record_panic(&store, &mut pipeline_ids, &join_err).await;
                        }
                    }
                }
                return Ok(());
            }
            tokio::select! {
                biased;
                _ = shutdown.recv() => shutting_down = true,
                Some(completed) = active.join_next_with_id() => {
                    match completed {
                        Ok((tokio_id, (_, Ok(())))) => {
                            pipeline_ids.remove(&tokio_id);
                        }
                        Ok((tokio_id, (id, Err(e)))) => {
                            pipeline_ids.remove(&tokio_id);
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
                        // A pipeline panicked: isolate it (R3). Record the
                        // panicked task with the existing failure semantics
                        // and keep processing siblings — never return, which
                        // would drop the JoinSet and abort every sibling.
                        Err(join_err) => {
                            record_panic(&store, &mut pipeline_ids, &join_err).await;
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

/// Record a panicked pipeline as failed with the existing lifecycle
/// semantics (`ERROR` outcome at the execution stage) and forget its
/// identity mapping. Cancelled pipelines (shutdown) are ignored.
async fn record_panic(
    store: &crate::storage::Store,
    pipeline_ids: &mut HashMap<TokioTaskId, String>,
    join_err: &tokio::task::JoinError,
) {
    let Some(id) = pipeline_ids.remove(&join_err.id()) else {
        tracing::error!("pipeline {join_err} has no task identity");
        return;
    };
    if join_err.is_cancelled() {
        return;
    }
    tracing::error!("task {} pipeline panicked: {join_err}", id);
    let detail = format!("pipeline panicked: {join_err}");
    // Best-effort: if finalization itself fails (storage outage), the row
    // stays running and the next worker start reconciles it as interrupted.
    if let Err(e) = store
        .finish(
            &id,
            TaskState::Failed,
            Some("ERROR"),
            Some((crate::task::Stage::Execution, &detail)),
            None,
        )
        .await
    {
        tracing::error!("cannot record panic failure for task {id}: {e}");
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
