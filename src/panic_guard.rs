//! Sanitized panic diagnostics for worker pipelines.
//!
//! Tokio catches pipeline panics and exposes only a `JoinError`, but the
//! process-wide Rust panic hook runs first and would print the panic payload
//! (potentially a secret) to stderr. This module installs one global hook and
//! marks the current pipeline with a poll-scoped thread-local context: the
//! marker is set only for the duration of a future poll, so async suspension
//! and Tokio thread migration cannot leave it set, and concurrent pipelines
//! on other threads keep independent contexts. Panics outside a protected
//! poll delegate to the previously installed hook unchanged.

use std::cell::RefCell;
use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::sync::{Arc, Once, OnceLock};
use std::task::{Context, Poll};

thread_local! {
    static PROTECTED_TASK: RefCell<Option<Arc<str>>> = const { RefCell::new(None) };
}

type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static>;

static PREVIOUS_HOOK: OnceLock<PanicHook> = OnceLock::new();
static HOOK_INIT: Once = Once::new();

/// Install the sanitizing panic hook once for the process.
pub fn init() {
    HOOK_INIT.call_once(|| {
        let previous = std::panic::take_hook();
        let _ = PREVIOUS_HOOK.set(previous);
        std::panic::set_hook(Box::new(|info| {
            let task_id = PROTECTED_TASK.with(|cell| cell.borrow().clone());
            if let Some(task_id) = task_id {
                // Sanitized only: never include the panic payload, location,
                // thread name, JoinError display or backtrace.
                let mut stderr = std::io::stderr().lock();
                let _ = writeln!(stderr, "task {task_id} pipeline panicked");
                return;
            }
            if let Some(previous) = PREVIOUS_HOOK.get() {
                previous(info);
            }
        }));
    });
}

fn enter(task_id: Arc<str>) -> Option<Arc<str>> {
    PROTECTED_TASK.with(|cell| cell.borrow_mut().replace(task_id))
}

struct Restore(Option<Arc<str>>);

impl Drop for Restore {
    fn drop(&mut self) {
        let previous = self.0.take();
        PROTECTED_TASK.with(|cell| {
            *cell.borrow_mut() = previous;
        });
    }
}

/// Future wrapper that associates every poll with the protected pipeline's
/// task id. The context is restored on normal return, async suspension and
/// unwind, so no marker survives a poll or crosses a worker thread.
pub struct ProtectedPipeline<F> {
    task_id: Arc<str>,
    inner: F,
}

pub fn protect_pipeline<F>(task_id: &str, inner: F) -> ProtectedPipeline<F>
where
    F: Future,
{
    ProtectedPipeline {
        task_id: Arc::from(task_id),
        inner,
    }
}

impl<F: Future> Future for ProtectedPipeline<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `inner` is never moved after pinning; this wrapper only
        // projects the pinned reference to the inner future.
        let this = unsafe { self.get_unchecked_mut() };
        let previous = enter(this.task_id.clone());
        let _restore = Restore(previous);
        let inner = unsafe { Pin::new_unchecked(&mut this.inner) };
        inner.poll(cx)
    }
}
