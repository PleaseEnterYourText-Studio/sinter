//! Cancellation for pending async ops (the `AbortController`/`AbortSignal`
//! primitive on the Rust side).
//!
//! Week 4 (`sinter-web`) will expose a JavaScript-visible `AbortController`;
//! this module is the core primitive it will sit on. An [`AbortHandle`] is a
//! cloneable, thread-safe one-shot flag:
//!
//! * the op dispatch clones the handle returned by
//!   [`OpInvocation::create_cancellable_pending_promise`](crate::OpInvocation::create_cancellable_pending_promise)
//!   and gives a clone to the worker that performs the async work;
//! * the worker polls [`AbortHandle::is_aborted`] to stop early (cancellation
//!   is cooperative — the host never kills a worker thread);
//! * cancelling (`abort`) marks the pending promise so
//!   [`RuntimeCore::poll_event_loop`](crate::RuntimeCore::poll_event_loop)
//!   rejects it with an `AbortError` on the owning thread at the next poll;
//! * a completion for an already-aborted promise id arrives after the promise
//!   was reaped and is ignored (first settlement wins).
//!
//! The flag only uses atomics, so aborting is safe from any thread, including
//! after the runtime has been dropped (in which case nothing is left to reap).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Cloneable, thread-safe cancellation handle for one pending async op.
///
/// Clones share the same state: aborting any clone aborts all of them. The
/// handle is one-shot; once aborted it stays aborted.
#[derive(Clone, Debug, Default)]
pub struct AbortHandle {
    state: Arc<AbortState>,
}

#[derive(Debug, Default)]
struct AbortState {
    aborted: AtomicBool,
}

impl AbortHandle {
    /// Creates a handle in the not-aborted state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the associated operation as aborted.
    ///
    /// Returns `true` when this call performed the transition (the first
    /// abort); later calls are idempotent and return `false`.
    pub fn abort(&self) -> bool {
        !self.state.aborted.swap(true, Ordering::AcqRel)
    }

    /// Whether the operation has been aborted.
    #[must_use]
    pub fn is_aborted(&self) -> bool {
        self.state.aborted.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abort_transitions_once_and_is_idempotent() {
        let handle = AbortHandle::new();
        assert!(!handle.is_aborted());
        assert!(handle.abort());
        assert!(handle.is_aborted());
        // Idempotent: the second abort did not transition anything.
        assert!(!handle.abort());
        assert!(handle.is_aborted());
    }

    #[test]
    fn clones_share_state() {
        let handle = AbortHandle::new();
        let clone = handle.clone();
        assert!(!clone.is_aborted());
        assert!(clone.abort());
        assert!(handle.is_aborted());
        assert!(clone.is_aborted());
        assert!(!handle.abort());
    }
}
