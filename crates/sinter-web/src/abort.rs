//! JS-visible `AbortController`/`AbortSignal` on top of the core
//! [`AbortHandle`](sinter_core::AbortHandle) primitive.
//!
//! Four ops give the bootstrap JS exactly what it needs; all resource
//! bookkeeping stays in [`OpState`]:
//!
//! * `op_new_abort_controller` — create an `AbortHandle`, store it as a
//!   resource, return the rid (the bootstrap JS calls this lazily, on the
//!   first abort/`aborted` read/`deferWithSignal`; a never-touched signal
//!   allocates no native resource);
//! * `op_abort_signal` — flip the handle's flag and return whether this call
//!   performed the transition (idempotent at the flag level; JS dispatches
//!   only on the winning transition);
//! * `op_signal_is_aborted` — read the flag so the JS `aborted` getter sees
//!   native-side aborts;
//! * `op_defer_with_signal` — the fetch-style bridge: bind an existing
//!   handle to a fresh pending promise via
//!   [`OpInvocation::create_pending_promise_with_abort`].
//!
//! # rid reclamation responsibilities (Week-4 contract, per op)
//!
//! | Resource | Creator | Normal close | On abort | Runtime drop |
//! |---|---|---|---|---|
//! | `AbortHandle` (rid) | `op_new_abort_controller` (allocated lazily by JS) | no explicit close needed (atomic flag, no external resource) | never closed — the abort itself changes no ownership | destroyed with `OpState`, exactly once (Week-2 rid-leak tests cover the mechanism) |
//! | pending promise | `op_defer_with_signal` | removed on settlement | reaped by `poll_event_loop` with an `AbortError`; rid is released by the reaping path, not by the abort | `CellRoot` released by the pending-table drop |

use sinter_core::{
    AbortHandle, Extension, OpDescriptor, OpError, OpInvocation, OpResult, OpState, Value,
};

/// Extension-state key under which `op_defer_with_signal` records the id of
/// the promise it most recently deferred.
///
/// Diagnostics and tests use this to post late completions through a
/// [`sinter_core::CompletionSender`] without poking at the internal pending
/// table. It always holds the *last* deferred id only.
pub const LAST_DEFERRED_PROMISE_ID: &str = "web.last_deferred_promise_id";

/// Bootstrap scripts, concatenated at compile time. Order matters: the
/// abort bootstrap installs the `web` namespace that the later scripts
/// extend, `ReadableStream` must exist before `Request`/`Response` accept
/// stream bodies and build lazy body streams on `body`, `URL`/
/// `URLSearchParams` plus `Headers` must exist before the request bootstrap
/// builds `Request`/`Response` on top of them, and the fetch bootstrap needs
/// `Request`/`Response`, `ReadableStream` and the shared internals. The crypto
/// bootstrap is self-contained and runs last.
const BOOTSTRAP: &str = concat!(
    include_str!("abort_bootstrap.js"),
    include_str!("streams_bootstrap.js"),
    include_str!("url_bootstrap.js"),
    include_str!("headers_bootstrap.js"),
    include_str!("request_bootstrap.js"),
    include_str!("fetch_bootstrap.js"),
    include_str!("crypto_bootstrap.js"),
);

fn op_new_abort_controller(
    state: &mut OpState,
    _: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    // Checked before insertion so an overflow cannot leave an orphan handle.
    if state.allocated_count() >= i32::MAX as u32 {
        return Err(OpError::internal("rid exceeds i32"));
    }
    let rid = state.put(AbortHandle::new());
    // Rids are monotonic and tiny in practice; i32 keeps the JS side a plain
    // number (mirrors the `sinter-core` test ops).
    let rid = i32::try_from(rid).map_err(|_| OpError::internal("rid exceeds i32"))?;
    Ok(OpResult::Sync(Value::from_i32(rid)))
}

fn op_abort_signal(
    state: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let rid = invocation.arg_u32(0)?;
    let Some(handle) = state.get::<AbortHandle>(rid) else {
        return Err(OpError::ResourceNotFound { rid });
    };
    // `abort()` returns false when the signal was already aborted. Return
    // that transition to JS instead of dropping it, so the JS side can
    // dispatch 'abort' exactly once and write the reason only on the winning
    // transition (a worker may abort the same handle between two JS steps).
    let transitioned = handle.abort();
    Ok(OpResult::Sync(Value::from_bool(transitioned)))
}

fn op_signal_is_aborted(
    state: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let rid = invocation.arg_u32(0)?;
    let Some(handle) = state.get::<AbortHandle>(rid) else {
        return Err(OpError::ResourceNotFound { rid });
    };
    Ok(OpResult::Sync(Value::from_bool(handle.is_aborted())))
}

fn op_defer_with_signal(
    state: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let rid = invocation.arg_u32(0)?;
    // Clone out of the state so the borrow is released before the pending
    // table (held by `invocation`) is touched.
    let handle = state
        .get::<AbortHandle>(rid)
        .cloned()
        .ok_or(OpError::ResourceNotFound { rid })?;
    let promise_id = invocation.create_pending_promise_with_abort(handle)?;
    let _ = state.set_extension(LAST_DEFERRED_PROMISE_ID, promise_id);
    Ok(OpResult::Async { promise_id })
}

/// Standard web primitives for Sinter (Step 1: `AbortController`/`AbortSignal`).
#[derive(Debug, Default)]
pub struct WebExtension;

impl Extension for WebExtension {
    fn name(&self) -> &'static str {
        "web"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        let mut ops = vec![
            OpDescriptor::sync("op_new_abort_controller", op_new_abort_controller),
            OpDescriptor::sync("op_abort_signal", op_abort_signal),
            OpDescriptor::sync("op_signal_is_aborted", op_signal_is_aborted),
            OpDescriptor::asynchronous("op_defer_with_signal", op_defer_with_signal),
        ];
        ops.extend(crate::url::descriptors());
        ops.extend(crate::fetch::descriptors());
        ops.extend(crate::crypto::descriptors());
        ops
    }

    fn bootstrap_js(&self) -> &'static str {
        BOOTSTRAP
    }
}
