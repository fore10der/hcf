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
    notification_dispatcher: Option<crate::notifications::Dispatcher>,
}

/// Persistent shutdown observation over a broadcast channel (R1).
/// Treats already-observed state, lagged receivers and closed senders as
/// shutdown so multiple signals arriving before consumption are never
/// mistaken for an empty channel.
struct Shutdown {
    rx: tokio::sync::broadcast::Receiver<()>,
    observed: bool,
}

impl Shutdown {
    fn new(rx: tokio::sync::broadcast::Receiver<()>) -> Self {
        Self {
            rx,
            observed: false,
        }
    }

    fn observe_now(&mut self) -> bool {
        if self.observed {
            return true;
        }
        match self.rx.try_recv() {
            Ok(())
            | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))
            | Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {
                self.observed = true;
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {}
        }
        self.observed
    }

    async fn wait(&mut self) {
        if self.observed {
            return;
        }
        match self.rx.recv().await {
            Ok(())
            | Err(tokio::sync::broadcast::error::RecvError::Lagged(_))
            | Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                self.observed = true;
            }
        }
    }
}

async fn sleep_until_optional(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

impl Worker {
    pub fn new(orchestrator: Orchestrator) -> Self {
        Self {
            orchestrator,
            poll_interval: Duration::from_secs(5),
            max_concurrent_tasks: 1,
            notification_dispatcher: None,
        }
    }

    pub fn with_notification_dispatcher(
        mut self,
        dispatcher: crate::notifications::Dispatcher,
    ) -> Self {
        self.notification_dispatcher = Some(dispatcher);
        self
    }

    /// Run until cancelled. Reconciles interrupted executions from a
    /// previous worker before claiming new tasks (R23). Slots fill in FIFO
    /// order; each slot is held until the task's whole pipeline (executor,
    /// validation, repairs) finishes.
    pub async fn run(
        mut self,
        shutdown_rx: tokio::sync::broadcast::Receiver<()>,
    ) -> anyhow::Result<()> {
        // Install the sanitized panic hook before any protected pipeline can
        // execute; Once keeps concurrent workers/tests safe.
        crate::panic_guard::init();
        let store = self.orchestrator.store.clone();
        let interrupted = store.reconcile_interrupted().await?;
        for t in interrupted {
            tracing::warn!(
                "task {} was interrupted by a previous worker shutdown; marked failed",
                t.id
            );
        }
        let mut shutdown = Shutdown::new(shutdown_rx);
        let injected_dispatcher = self.notification_dispatcher.take();
        let notification_config = match injected_dispatcher.as_ref() {
            Some(dispatcher) => dispatcher.notification_config(),
            None => store.load_machine_config(),
        };
        let notification_config = match notification_config {
            Ok(config) => config,
            Err(e) => {
                tracing::warn!("cannot load notification configuration: {e}");
                crate::secrets::MachineConfig::default()
            }
        };
        let mut dispatcher_task = if notification_config.notifications.telegram.enabled {
            let dispatch_shutdown = shutdown.rx.resubscribe();
            if let Some(dispatcher) = injected_dispatcher {
                Some(tokio::spawn(async move {
                    if let Err(e) = dispatcher.run(dispatch_shutdown).await {
                        tracing::error!("notification dispatcher stopped: {e}");
                    }
                }))
            } else {
                let dispatcher = crate::notifications::Dispatcher::new(store.clone());
                tokio::spawn(async move {
                    if let Err(e) = dispatcher.run(dispatch_shutdown).await {
                        tracing::error!("notification dispatcher stopped: {e}");
                    }
                });
                None
            }
        } else {
            None
        };
        let limit = self.max_concurrent_tasks.max(1) as usize;
        tracing::info!(
            "worker started (poll interval {}s, max {} concurrent task(s))",
            self.poll_interval.as_secs(),
            limit
        );
        let poll_interval = self.poll_interval;
        let orchestrator = Arc::new(self.orchestrator);
        let mut active: JoinSet<(String, i64, crate::error::Result<()>)> = JoinSet::new();
        // Panic identity: `JoinError` only carries the tokio task id, so map
        // it to the factory task id and execution generation at spawn time
        // (R9/R8).
        let mut pipeline_ids: HashMap<TokioTaskId, (String, i64)> = HashMap::new();
        let mut shutting_down = false;
        let mut claim_backoff = Duration::from_millis(100);
        let mut next_claim_at: Option<tokio::time::Instant> = None;
        loop {
            // Fill free slots with the oldest queued tasks (R17): claiming
            // stays atomic (`UPDATE ... WHERE state='queued'`), so a task
            // never runs twice even with several free slots. Once shutdown
            // has been observed no further claim starts (R1/R2).
            while !shutting_down && active.len() < limit {
                if shutdown.observe_now() {
                    shutting_down = true;
                    break;
                }
                if let Some(deadline) = next_claim_at {
                    if tokio::time::Instant::now() < deadline {
                        break;
                    }
                }
                match store.claim_next_task().await {
                    Ok(Some(task)) => {
                        claim_backoff = Duration::from_millis(100);
                        next_claim_at = None;
                        // A shutdown signal that arrived while the claim was
                        // in flight must not start a new pipeline. The claim
                        // already committed, so the row stays `running` and
                        // the next worker start reconciles it as interrupted
                        // instead of it being silently requeued (R2/R6).
                        if shutdown.observe_now() {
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
                        let generation = task.claim_generation;
                        let mapped = (id.clone(), generation);
                        let guard_id = id.clone();
                        let handle = active.spawn(crate::panic_guard::protect_pipeline(
                            &guard_id,
                            async move {
                                let result = orchestrator.run_task(task).await;
                                (id, generation, result)
                            },
                        ));
                        pipeline_ids.insert(handle.id(), mapped);
                    }
                    Ok(None) => {
                        claim_backoff = Duration::from_millis(100);
                        next_claim_at = None;
                        break;
                    }
                    // A transient storage failure while claiming must not
                    // terminate the worker or abort active pipelines: log it
                    // and schedule a bounded backoff retry (R11/R12). The
                    // main select below keeps processing completions and
                    // panics while the retry deadline is pending (R13).
                    Err(e) => {
                        tracing::warn!(
                            "task claim failed: {e}; retrying in {} ms",
                            claim_backoff.as_millis()
                        );
                        let delay = claim_backoff;
                        claim_backoff = (claim_backoff * 2).min(poll_interval);
                        next_claim_at = Some(tokio::time::Instant::now() + delay);
                        break;
                    }
                }
            }
            if !shutting_down && shutdown.observe_now() {
                shutting_down = true;
            }
            if shutting_down {
                if active.is_empty() {
                    tracing::info!("worker shutting down");
                    if let Some(task) = dispatcher_task.take() {
                        task.abort();
                        let _ = task.await;
                    }
                    return Ok(());
                }
                tracing::info!(
                    "worker shutting down; stopping {} active executor(s)",
                    active.len()
                );
                // Abandon every running pipeline *before* signalling its
                // process: dropping a future at its current await point
                // cancels the task without finalizing it, so the row stays
                // running/validating and the next worker start reconciles it
                // as interrupted (R4/R6). The drops tear down managed
                // process groups: `ExecutorGroup::Drop`, the validation
                // `ProcessGroupGuard` and the Git `GitProcessGuard` SIGKILL
                // each group and its descendants.
                active.abort_all();
                while let Some(completed) = active.join_next_with_id().await {
                    match completed {
                        Ok((tokio_id, _)) => {
                            pipeline_ids.remove(&tokio_id);
                        }
                        Err(join_err) => {
                            if join_err.is_cancelled() {
                                pipeline_ids.remove(&join_err.id());
                            } else {
                                record_panic(&store, &mut pipeline_ids, &join_err).await;
                            }
                        }
                    }
                }
                if let Some(task) = dispatcher_task.take() {
                    task.abort();
                    let _ = task.await;
                }
                return Ok(());
            }
            if active.is_empty() {
                if let Some(deadline) = next_claim_at {
                    tokio::select! {
                        _ = shutdown.wait() => { shutting_down = true; }
                        _ = tokio::time::sleep_until(deadline) => {}
                    }
                } else {
                    // Idle: wait for the next interval or shutdown.
                    tokio::select! {
                        _ = shutdown.wait() => { shutting_down = true; }
                        _ = tokio::time::sleep(poll_interval) => {}
                    }
                }
                continue;
            }
            let retry_deadline = next_claim_at;
            let can_retry_claim = active.len() < limit && retry_deadline.is_some();
            tokio::select! {
                biased;
                _ = shutdown.wait() => shutting_down = true,
                Some(completed) = active.join_next_with_id() => {
                    match completed {
                        Ok((tokio_id, (_, _, Ok(())))) => {
                            pipeline_ids.remove(&tokio_id);
                        }
                        Ok((tokio_id, (id, generation, Err(e)))) => {
                            pipeline_ids.remove(&tokio_id);
                            tracing::error!("task {} storage error: {e}", id);
                            // Defensive: force a terminal record so the task
                            // cannot be silently re-claimed. Failures never
                            // break the loop (R11).
                            let detail = format!("worker error: {e}");
                            match store
                                .finish_owned(
                                    &id,
                                    generation,
                                    TaskState::Failed,
                                    Some("failed"),
                                    Some((crate::task::Stage::Execution, &detail)),
                                    None,
                                )
                                .await
                            {
                                Ok(crate::storage::FinalizationOutcome::Committed) => {}
                                Ok(crate::storage::FinalizationOutcome::Rejected) => {
                                    tracing::info!(
                                        "task {id} worker error finalization rejected; task no longer owned"
                                    );
                                }
                                Err(finish_err) => {
                                    tracing::error!("cannot record worker error for task {id}: {finish_err}");
                                }
                            }
                        }
                        // A pipeline panicked: isolate it (R9). Record the
                        // panicked task with the existing failure semantics
                        // and keep processing siblings — never return, which
                        // would drop the JoinSet and abort every sibling.
                        Err(join_err) => {
                            record_panic(&store, &mut pipeline_ids, &join_err).await;
                        }
                    }
                }
                _ = sleep_until_optional(retry_deadline), if can_retry_claim => {}
                // Capacity may exist while tasks run: re-check the queue on
                // the poll interval so new submissions start promptly.
                _ = tokio::time::sleep(poll_interval) => {}
            }
        }
    }
}

/// Record a panicked pipeline as failed with the existing lifecycle
/// semantics (`ERROR` outcome at the execution stage) and forget its
/// identity mapping. Cancelled pipelines (shutdown) are ignored. Panic
/// payloads are never persisted or logged (R10).
async fn record_panic(
    store: &crate::storage::Store,
    pipeline_ids: &mut HashMap<TokioTaskId, (String, i64)>,
    join_err: &tokio::task::JoinError,
) {
    let Some((id, generation)) = pipeline_ids.remove(&join_err.id()) else {
        tracing::error!("pipeline join error has no task identity");
        return;
    };
    if join_err.is_cancelled() {
        return;
    }
    let detail = if join_err.is_panic() {
        "pipeline panicked"
    } else {
        "pipeline terminated unexpectedly"
    };
    tracing::error!("task {} {detail}", id);
    // Best-effort: if finalization itself fails (storage outage), the row
    // stays running and the next worker start reconciles it as interrupted.
    match store
        .finish_owned(
            &id,
            generation,
            TaskState::Failed,
            Some("ERROR"),
            Some((crate::task::Stage::Execution, detail)),
            None,
        )
        .await
    {
        Ok(crate::storage::FinalizationOutcome::Committed) => {}
        Ok(crate::storage::FinalizationOutcome::Rejected) => {
            tracing::info!("task {id} panic finalization rejected; task no longer owned");
        }
        Err(e) => {
            tracing::error!("cannot record panic failure for task {id}: {e}");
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
