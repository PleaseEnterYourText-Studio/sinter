//! `sinter-core` — the single-threaded runtime core of Sinter.
//!
//! This crate owns everything above the engine boundary:
//!
//! * [`RuntimeCore`]: VM lifecycle, the host execution context and realm, op
//!   dispatch, microtask draining and polling of the host event loop;
//! * [`OpState`]: monotonic `rid` resource table holding Rust resources only;
//! * [`OpRegistry`] / [`OpDescriptor`] / [`OpInvocation`] / [`OpResult`]: the
//!   synchronous op contract exposed to JavaScript as `Deno.core.ops.*`;
//! * [`Extension`]: the dependency-inversion point through which upper crates
//!   (`sinter-web`, `sinter-node-lite`, `sinter-ts`) contribute functionality
//!   without `sinter-core` depending on them;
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
//! Week-1 foundation: script evaluation, exception handling, sync ops with
//! `OpState`, extensions and timer scheduling are implemented and tested.
//! Promise-returning async ops, `AbortSignal` cancellation and the typed
//! `bytes`/`deno_core`-style fast path are tracked in `docs/status.md`.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

mod async_ops;
mod error;
mod event_loop;
mod extension;
mod ops;
mod runtime;
mod state;

pub use async_ops::{CompletionError, CompletionSendError, CompletionSender, CompletionValue};
pub use error::SinterError;
pub use event_loop::{EventLoop, PollReport};
pub use extension::Extension;
pub use ops::{OpDescriptor, OpDispatch, OpError, OpInvocation, OpRegistry, OpResult};
pub use runtime::{RuntimeCore, RuntimeOptions};
pub use state::OpState;

/// Engine types extension authors need in op signatures.
pub use sinter_libjs::api::{Value, Vm};
/// Process-wide JIT mode selector.
pub use sinter_libjs::jit::JitMode;
