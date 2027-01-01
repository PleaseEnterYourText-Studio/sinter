//! Task-level timing metrics collected by [`crate::RuntimeCore`].
//!
//! These are the four task-level phases from the host design (§3) and are
//! deliberately distinct from the CLI's lifecycle-level `RunReport` phases
//! (`resolve_transpile` / `init_bootstrap` / `execute_poll` /
//! `teardown_reclaim`): [`RuntimeMetrics`] measures work inside one runtime on
//! its owning thread, while `RunReport` measures wall-clock spans around the
//! whole process/worker lifecycle.
//!
//! All counters are owned by the single-threaded `RuntimeCore` on its owning
//! thread (no atomics). [`RuntimeCore::metrics`](crate::RuntimeCore::metrics)
//! returns a snapshot and
//! [`RuntimeCore::take_metrics`](crate::RuntimeCore::take_metrics) returns the
//! accumulated values and resets them to zero.
//!
//! # Accounting rules
//!
//! | Field | What it covers |
//! |---|---|
//! | [`queue_wait`](Self::queue_wait) | time completion messages spent sitting in the bounded completion queue, from the moment a slot was available and they were enqueued (`CompletionSender::fulfill`/`reject`/`try_*`) until `poll_event_loop` drained them. Producer-side backpressure (a blocking sender waiting for a free slot) is **not** included. This is a sum over messages, not a wall-clock interval: N concurrent completions add up. |
//! | [`op_marshal`](Self::op_marshal) | op boundary copies: `Uint8Array` argument copies (`arg_bytes`), `bytes_value` result copies, and `CompletionValue` → JS value decoding (string/`Bytes` allocation) when settling async ops |
//! | [`js_eval`](Self::js_eval) | executing JavaScript on the VM: `eval_script` parse + run, the module `parse` / `load_requested_modules` / `link` / `evaluate` calls, and host `EventLoop::poll` callbacks (timers + deferred events). `op_marshal` time spent inside a synchronous op call is subtracted, so `js_eval` and `op_marshal` are disjoint. |
//! | [`microtask_drain`](Self::microtask_drain) | microtask checkpoints (`drain_microtasks`). Nested `op_marshal` is subtracted as for `js_eval`. |
//!
//! `js_eval`, `op_marshal` and `microtask_drain` form a disjoint partition of
//! the measured work; `queue_wait` is a per-message sum that can overlap wall
//! time with the other phases. Idle/waiting time of the host thread (for
//! example a worker awaiting a network completion) is not attributed to any
//! counter.

use std::time::{Duration, Instant};

/// Task-level timing counters for one runtime (design §3 four task phases).
///
/// All durations accumulate over the lifetime of the runtime until
/// [`RuntimeCore::take_metrics`](crate::RuntimeCore::take_metrics) resets them.
/// The counters are wall-clock `std::time::Duration`s measured with `Instant`
/// on the owning thread.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RuntimeMetrics {
    /// Time completion messages spent queued in the bounded completion channel
    /// between enqueue and being drained by `poll_event_loop` (excludes the
    /// producer's backpressure wait; summed per message).
    pub queue_wait: Duration,
    /// Time spent on op-boundary marshalling copies: `arg_bytes` /
    /// `bytes_value` byte copies and decoding `CompletionValue` into JavaScript
    /// values when settling async promises.
    pub op_marshal: Duration,
    /// Time spent executing JavaScript: `eval_script` (parse + run), module
    /// parse/`load_requested_modules`/`link`/`evaluate`, and event-loop
    /// callbacks, excluding nested `op_marshal` time.
    pub js_eval: Duration,
    /// Time spent in microtask checkpoints (`drain_microtasks`), excluding
    /// nested `op_marshal` time.
    pub microtask_drain: Duration,
}

impl RuntimeMetrics {
    /// Whether every counter is zero.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        *self == Self::default()
    }
}

/// Start of a timed JavaScript span; remembers the `op_marshal` total so
/// synchronous op marshalling nested inside the span can be excluded.
pub(crate) struct MetricSpan {
    started: Instant,
    op_marshal_before: Duration,
}

impl MetricSpan {
    pub(crate) fn new(op_marshal_before: Duration) -> Self {
        Self {
            started: Instant::now(),
            op_marshal_before,
        }
    }

    pub(crate) fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    pub(crate) fn op_marshal_before(&self) -> Duration {
        self.op_marshal_before
    }
}
