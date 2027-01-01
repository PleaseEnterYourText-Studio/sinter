//! `sinter-core` — the single-threaded runtime core of Sinter.
//!
//! This crate owns everything above the engine boundary:
//!
//! * [`RuntimeCore`]: VM lifecycle, the host execution context and realm, op
//!   dispatch, microtask draining and polling of the host event loop;
//! * [`OpState`]: monotonic `rid` resource table holding Rust resources only;
//! * [`OpRegistry`] / [`OpDescriptor`] / [`OpInvocation`] / [`OpResult`]: the
//!   synchronous op contract exposed to extension bootstrap scripts under the
//!   temporary `Deno.core.ops.*` namespace (removed after registration; the
//!   bootstrap captures the op functions in closures);
//! * [`Extension`]: the dependency-inversion point through which upper crates
//!   (`sinter-web`, `sinter-node-lite`, `sinter-ts`) contribute functionality
//!   without `sinter-core` depending on them;
//! * [`AbortHandle`]: the core cancellation primitive for cancellable async
//!   ops (a JavaScript-visible `AbortController` will sit on this in Week 4);
//! * [`EventLoop`]: host side of the engine's `schedule`/`cancel`/`wake`/
//!   `unsupported` callback contract.
//!
//! # Dependency direction
//!
//! `sinter-core` depends only on `sinter-libjs`, `thiserror` and `std`. The
//! workspace check `scripts/check-deps.py` fails the build if a transitive
//! dependency on `sinter-web`, `sinter-node-lite`, `sinter-ts` or `sinter-cli`
//! appears.
//!
//! # Threading
//!
//! [`RuntimeCore`] is `!Send + !Sync` (it contains [`sinter_libjs::LibJsVm`]).
//! One core lives on one worker thread for its whole lifetime.
//!
//! # Current milestone
//!
//! Week-1 foundation (script evaluation, exceptions, sync ops, extensions,
//! timers) and Week-2 core (async ops over a bounded completion channel with
//! backpressure, `AbortHandle` cancellation of pending promises, rid-leak
//! assertions) are implemented and tested. `CompletionValue::Bytes` delivers
//! binary payloads from async ops as `Uint8Array` copies on the owning thread;
//! the synchronous `Uint8Array`/`ArrayBuffer` op fast path is still tracked in
//! `docs/status.md` as gap #3.
//!
//! # Backpressure and cancellation contract
//!
//! The async-op completion channel is bounded: off-thread producers use the
//! blocking [`CompletionSender::fulfill`]/[`CompletionSender::reject`] to apply
//! backpressure, while code running on the owning thread (including op
//! dispatch) must use the non-blocking `try_fulfill`/`try_reject` and treat
//! [`CompletionSendError::Full`] as a retry-later signal. As a safety net,
//! `fulfill`/`reject` called on the owning thread never block: they fall back
//! to a non-blocking send and report [`CompletionSendError::OwnerThread`] when
//! the queue is full. Pending promises
//! created with
//! [`OpInvocation::create_cancellable_pending_promise`](ops::OpInvocation::create_cancellable_pending_promise)
//! can be aborted; the next [`RuntimeCore::poll_event_loop`] rejects them with
//! an `AbortError`.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

mod abort;
mod async_ops;
mod error;
mod event_loop;
mod extension;
mod metrics;
mod module;
mod ops;
mod permissions;
mod runtime;
mod state;

pub use abort::AbortHandle;
pub use async_ops::{CompletionError, CompletionSendError, CompletionSender, CompletionValue};
pub use error::SinterError;
pub use event_loop::{EventLoop, PollReport};
pub use extension::Extension;
pub use metrics::RuntimeMetrics;
pub use module::{BuiltinModules, HostModule, HostModuleGraph};
pub use ops::{
    MAX_SYNC_OP_BYTES, OpDescriptor, OpDispatch, OpError, OpInvocation, OpRegistry, OpResult,
};
pub use permissions::{
    DenyReason, HostPattern, NetPermissions, NetRuleSet, NetTarget, PermissionDenied,
    PermissionParseError, Permissions,
};
pub use runtime::{RuntimeCore, RuntimeOptions};
pub use state::OpState;

/// Engine types extension authors need in op signatures.
pub use sinter_libjs::api::{Value, Vm};
/// Process-wide JIT mode selector.
pub use sinter_libjs::jit::JitMode;
