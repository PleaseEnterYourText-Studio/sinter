//! JS-visible `AbortController`/`AbortSignal` on top of the core
//! [`AbortHandle`](sinter_core::AbortHandle) primitive.
//!
//! Four ops give the bootstrap JS exactly what it needs; all resource
//! bookkeeping stays in [`OpState`]:
//!
//! * `op_new_abort_controller` — create an `AbortHandle`, store it as a
//!   resource, return the rid;
//! * `op_abort_signal` — flip the handle's flag (idempotent at the flag
//!   level; JS checks `aborted` first for dispatch semantics);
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
//! | `AbortHandle` (rid) | `op_new_abort_controller` | no explicit close needed (atomic flag, no external resource) | never closed — the abort itself changes no ownership | destroyed with `OpState`, exactly once (Week-2 rid-leak tests cover the mechanism) |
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
/// extend, and `URL`/`URLSearchParams` plus `Headers` must exist before the
/// request bootstrap builds `Request`/`Response` on top of them.
const BOOTSTRAP: &str = concat!(
    include_str!("abort_bootstrap.js"),
    include_str!("url_bootstrap.js"),
    include_str!("headers_bootstrap.js"),
    include_str!("request_bootstrap.js"),
);

fn op_new_abort_controller(
    state: &mut OpState,
    _: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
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
    // Idempotent at the flag level: `abort()` returns false when the signal
    // was already aborted. The JS side checks `aborted` first so listener
    // dispatch happens exactly once.
    handle.abort();
    Ok(OpResult::Sync(Value::UNDEFINED))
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
        ops
    }

    fn bootstrap_js(&self) -> &'static str {
        BOOTSTRAP
    }
}
