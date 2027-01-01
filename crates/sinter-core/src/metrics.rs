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
//! | Field | What it covers |
//! |---|---|
//! | [`queue_wait`](Self::queue_wait) | completion messages waiting in the bounded channel from enqueue (`CompletionSender::fulfill`/`reject`/`try_*`) until `poll_event_loop` drains them |
//! | [`op_marshal`](Self::op_marshal) | op boundary copies: `Uint8Array` argument copies (`arg_bytes`), `bytes_value` result copies, and `CompletionValue` → JS value decoding (string/`Bytes` allocation) when settling async ops |
//! | [`js_eval`](Self::js_eval) | executing JavaScript on the VM: `eval_script` parse + run, and the module `load_requested_modules` / `link` / `evaluate` calls |
//! | [`microtask_drain`](Self::microtask_drain) | microtask checkpoints (`drain_microtasks`) plus host event-loop polling (`EventLoop::poll`) |

use std::time::Duration;

/// Task-level timing counters for one runtime (design §3 four task phases).
///
/// All durations accumulate over the lifetime of the runtime until
/// [`RuntimeCore::take_metrics`](crate::RuntimeCore::take_metrics) resets them.
/// The counters are wall-clock `std::time::Duration`s measured with `Instant`
/// on the owning thread.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RuntimeMetrics {
    /// Time completion messages spent queued in the bounded completion channel
    /// between enqueue and being drained by `poll_event_loop`.
    pub queue_wait: Duration,
    /// Time spent on op-boundary marshalling copies: `arg_bytes` /
    /// `bytes_value` byte copies and decoding `CompletionValue` into JavaScript
    /// values when settling async promises.
    pub op_marshal: Duration,
    /// Time spent executing JavaScript: `eval_script` (parse + run) and module
    /// `load_requested_modules` / `link` / `evaluate`.
    pub js_eval: Duration,
    /// Time spent in microtask checkpoints and host event-loop polling:
    /// `drain_microtasks` plus `EventLoop::poll`.
    pub microtask_drain: Duration,
}

impl RuntimeMetrics {
    /// Whether every counter is zero.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        *self == Self::default()
    }
}
