//! Synchronous and asynchronous op definitions shared by extensions.
//!
//! An *op* is the only way JavaScript calls into the host. Ops are registered
//! once by an [`crate::Extension`] and temporarily exposed to that extension's
//! bootstrap script as `Deno.core.ops.<name>`; the namespace is frozen during
//! registration and removed from `globalThis` before user code runs. Bootstrap
//! scripts therefore capture the op functions in closures. The dispatch
//! function receives exclusive access to the core's [`OpState`] and a typed
//! view over the call arguments.
//!
//! # Contract
//!
//! * Dispatch runs on the VM's owning thread with the VM in a normal call
//!   frame, so reading arguments and returning a value are safe.
//! * Dispatch must not call back into JavaScript synchronously while the
//!   `OpState` borrow is held. The runtime detects reentrancy with
//!   `try_borrow_mut` and turns it into a JavaScript `Error` instead of a
//!   panic.
//! * A panic in dispatch is caught at the op boundary and reported to
//!   JavaScript as an `Error` named after the op and panic message; it must
//!   never unwind into the VM (which aborts the process).
//! * Synchronous ops return [`OpResult::Sync`]. Asynchronous ops create a
//!   pending promise with [`OpInvocation::create_pending_promise`], hand the
//!   returned id (and a clone of [`OpInvocation::completion_sender`]) to the
//!   work that will finish later, and return [`OpResult::Async`]. The runtime
//!   settles the promise when a completion message is drained by
//!   `poll_event_loop`, then drains microtasks.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::time::Instant;

use sinter_libjs::ak::Utf16String;
use sinter_libjs::api::{
    ArrayBufferOrder, Attribute, ErrorKind, Gc, Object, PrimitiveString, Promise,
    PropertyAttributes, PropertyKey, Realm, Throw, ThrowCompletionOr, TypedArrayBase, Uint8Array,
    Utf16View, Value, Vm, make_typed_array_with_buffer_witness_record, typed_array_byte_length,
};

use crate::abort::AbortHandle;
use crate::async_ops::{CompletionSender, PendingPromises};
use crate::error::SinterError;
use crate::metrics::RuntimeMetrics;
use crate::permissions::PermissionDenied;
use crate::state::OpState;

/// Maximum byte length accepted by [`OpInvocation::arg_bytes`].
///
/// A synchronous op call copies the `Uint8Array` bytes into host memory on the
/// owning thread, so without a bound a single JS call could force an unbounded
/// allocation. The limit is 64 MiB — deliberately aligned with the largest
/// binary body the workspace already accepts (`sinter-web`'s `fetch` response
/// body cap of 64 MiB) so no existing legitimate payload is rejected:
///
/// * `fetch` request bodies reach the host as Latin-1 wire strings, not
///   through `arg_bytes`;
/// * `fetch` response bodies travel the other direction as
///   [`crate::CompletionValue::Bytes`];
/// * `crypto.subtle`'s 64 KiB limit is a bootstrap-side budget for a
///   different path and is intentionally not copied here.
///
/// Views longer than the limit are rejected with a `RangeError`
/// ([`OpError::Range`]) named after the op and parameter, before any host
/// allocation happens.
pub const MAX_SYNC_OP_BYTES: usize = 64 * 1024 * 1024;

/// Error returned by an op dispatch function or an argument conversion.
///
/// At the JS boundary these map to standard JavaScript errors:
/// `TypeError`, `RangeError`, `Error`, or a rethrow of [`OpError::Thrown`].
#[derive(Debug)]
pub enum OpError {
    /// A `TypeError` with the given message.
    Type(String),
    /// A `RangeError` with the given message.
    Range(String),
    /// A generic `Error` with the given message.
    Internal(String),
    /// The requested resource id is not in the table.
    ResourceNotFound {
        /// Requested id.
        rid: u32,
    },
    /// The resource id exists but holds a different Rust type.
    ResourceTypeMismatch {
        /// Requested id.
        rid: u32,
    },
    /// The operation is not allowed by the runtime's permission policy.
    ///
    /// Surfaces in JavaScript as an `Error` whose `name` is
    /// `PermissionDenied` and whose `code` is `ERR_PERMISSION_DENIED`.
    PermissionDenied(PermissionDenied),
    /// Rethrow a JavaScript value produced inside the op (for example by
    /// calling `Function.prototype.call` on a JS callback).
    Thrown(Value),
}

impl OpError {
    /// Convenience constructor for [`OpError::Type`].
    pub fn type_error(message: impl Into<String>) -> Self {
        Self::Type(message.into())
    }

    /// Convenience constructor for [`OpError::Range`].
    pub fn range_error(message: impl Into<String>) -> Self {
        Self::Range(message.into())
    }

    /// Convenience constructor for [`OpError::Internal`].
    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }

    /// Convenience constructor for [`OpError::PermissionDenied`].
    pub fn permission_denied(denied: PermissionDenied) -> Self {
        Self::PermissionDenied(denied)
    }

    /// Converts this op error into a JavaScript throw for `vm`.
    ///
    /// The returned error type is the engine's `ThrowCompletionOr`, so the
    /// boundary function can `return` it directly.
    pub fn into_throw<T>(self, vm: &Vm) -> ThrowCompletionOr<T> {
        match self {
            Self::Type(message) => vm.throw_completion_with_message(ErrorKind::TypeError, message),
            Self::Range(message) => {
                vm.throw_completion_with_message(ErrorKind::RangeError, message)
            }
            Self::Internal(message) => vm.throw_completion_with_message(ErrorKind::Error, message),
            Self::ResourceNotFound { rid } => vm.throw_completion_with_message(
                ErrorKind::TypeError,
                format!("resource id {rid} is not open"),
            ),
            Self::ResourceTypeMismatch { rid } => vm.throw_completion_with_message(
                ErrorKind::TypeError,
                format!("resource id {rid} has an unexpected type"),
            ),
            Self::PermissionDenied(denied) => match vm.current_realm() {
                Some(realm) => Err(Throw::new(permission_denied_value(vm, realm, &denied))),
                None => vm.throw_completion_with_message(ErrorKind::Error, denied.to_string()),
            },
            Self::Thrown(value) => Err(Throw::new(value)),
        }
    }
}

impl fmt::Display for OpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Type(message) => write!(formatter, "TypeError: {message}"),
            Self::Range(message) => write!(formatter, "RangeError: {message}"),
            Self::Internal(message) => write!(formatter, "Error: {message}"),
            Self::ResourceNotFound { rid } => write!(formatter, "resource id {rid} is not open"),
            Self::ResourceTypeMismatch { rid } => {
                write!(formatter, "resource id {rid} has an unexpected type")
            }
            Self::PermissionDenied(denied) => write!(formatter, "{denied}"),
            Self::Thrown(_) => formatter.write_str("op threw a JavaScript value"),
        }
    }
}

impl std::error::Error for OpError {}

/// Result of dispatching an op.
#[derive(Debug)]
pub enum OpResult {
    /// The op completed synchronously with a JavaScript value.
    Sync(Value),
    /// The op started asynchronous work and registered a pending promise with
    /// [`OpInvocation::create_pending_promise`].
    ///
    /// The boundary returns that promise to JavaScript. Settlement happens on
    /// the owning thread when the completion message posted through
    /// [`OpInvocation::completion_sender`] is drained by
    /// `RuntimeCore::poll_event_loop`.
    Async {
        /// Identifier of the pending promise registered with the runtime.
        promise_id: u32,
    },
}

/// Type of an op dispatch function.
pub type OpDispatch = fn(&mut OpState, &mut OpInvocation<'_>) -> Result<OpResult, OpError>;

/// Static description of one op.
#[derive(Clone, Copy, Debug)]
pub struct OpDescriptor {
    /// Name exposed under `Deno.core.ops.<name>`.
    pub name: &'static str,
    /// Whether the op returns a promise instead of an immediate value.
    pub is_async: bool,
    /// Dispatch function.
    pub dispatch: OpDispatch,
}

impl OpDescriptor {
    /// Creates a descriptor with explicit async flag.
    #[must_use]
    pub const fn new(name: &'static str, is_async: bool, dispatch: OpDispatch) -> Self {
        Self {
            name,
            is_async,
            dispatch,
        }
    }

    /// Creates a synchronous op descriptor.
    #[must_use]
    pub const fn sync(name: &'static str, dispatch: OpDispatch) -> Self {
        Self::new(name, false, dispatch)
    }

    /// Creates an asynchronous op descriptor.
    #[must_use]
    pub const fn asynchronous(name: &'static str, dispatch: OpDispatch) -> Self {
        Self::new(name, true, dispatch)
    }
}

/// Allocates an engine string rooted in the current call frame. Shared by
/// [`OpInvocation::string_value`] and the runtime's completion settlement so
/// there is exactly one place where UTF-8 crosses into UTF-16 values.
pub(crate) fn js_string_value(vm: &Vm, text: &str) -> Value {
    Value::from_string(PrimitiveString::create(vm, Utf16String::from_utf8(text)))
}

/// Builds the `PermissionDenied` `Error` object shared by synchronous op
/// throws and asynchronous promise rejections.
///
/// The instance is a plain `Error` whose `name` is `PermissionDenied` and
/// whose `code` is `ERR_PERMISSION_DENIED`, so JS code can branch on the
/// error name without string-matching messages.
pub(crate) fn permission_denied_value(
    vm: &Vm,
    realm: Gc<Realm>,
    denied: &PermissionDenied,
) -> Value {
    let error = ErrorKind::Error.create(vm, realm, Utf16String::from_utf8(&denied.to_string()));
    let object = error.upcast::<Object>();
    let attributes = PropertyAttributes::new(Attribute::WRITABLE | Attribute::CONFIGURABLE);
    object.define_direct_property(
        vm,
        &PropertyKey::from_utf8("name"),
        Value::from_string(PrimitiveString::create(
            vm,
            Utf16String::from_utf8("PermissionDenied"),
        )),
        attributes,
    );
    object.define_direct_property(
        vm,
        &PropertyKey::from_utf8("code"),
        Value::from_string(PrimitiveString::create(
            vm,
            Utf16String::from_utf8("ERR_PERMISSION_DENIED"),
        )),
        attributes,
    );
    Value::from_object(error)
}

/// Typed view over the arguments of one op call.
///
/// Conversions that run user code (`ToString`, `ToNumber`) can throw; they
/// return [`OpError`] so the op can propagate the failure unchanged.
pub struct OpInvocation<'a> {
    vm: &'a Vm,
    name: &'static str,
    pending: Option<&'a mut PendingPromises>,
    completions: &'a CompletionSender,
    /// Shared task-level metrics (single-threaded, owning thread only) used to
    /// record boundary marshalling copies for `RuntimeMetrics::op_marshal`.
    metrics: Option<&'a RefCell<RuntimeMetrics>>,
}

impl<'a> OpInvocation<'a> {
    /// Creates a view for `name` against the currently running call frame.
    pub(crate) fn new(
        vm: &'a Vm,
        name: &'static str,
        pending: Option<&'a mut PendingPromises>,
        completions: &'a CompletionSender,
        metrics: Option<&'a RefCell<RuntimeMetrics>>,
    ) -> Self {
        Self {
            vm,
            name,
            pending,
            completions,
            metrics,
        }
    }

    /// Records marshalling time into `RuntimeMetrics::op_marshal`.
    fn record_marshal(&self, started: Instant) {
        if let Some(metrics) = self.metrics
            && let Ok(mut metrics) = metrics.try_borrow_mut()
        {
            metrics.op_marshal += started.elapsed();
        }
    }

    /// Creates a pending promise for asynchronous work and returns its
    /// monotonically increasing id.
    ///
    /// The promise itself is returned to JavaScript by returning
    /// [`OpResult::Async`] with the same id. Call this from the op dispatch
    /// function before returning; settlement from another thread is done with
    /// [`CompletionSender`]. The promise cannot be cancelled; use
    /// [`Self::create_cancellable_pending_promise`] when the work should be
    /// abortable.
    ///
    /// # Errors
    ///
    /// Fails with [`OpError::Internal`] when there is no running realm or the
    /// runtime's pending-promise table is no longer available (for example,
    /// after the runtime has been dropped).
    pub fn create_pending_promise(&mut self) -> Result<u32, OpError> {
        self.create_cancellable_pending_promise().map(|(id, _)| id)
    }

    /// Creates a pending promise plus an [`AbortHandle`], returning both.
    ///
    /// Aborting the handle (from the owning thread, a worker thread, or
    /// [`Self::abort_pending`]) makes the next
    /// `RuntimeCore::poll_event_loop` reject the promise with an `AbortError`
    /// and removes it from the pending table; a completion that arrives for
    /// the aborted id afterwards is ignored. Give a clone of the handle to
    /// the worker performing the async work so it can poll
    /// [`AbortHandle::is_aborted`] and stop early.
    ///
    /// # Errors
    ///
    /// Same as [`Self::create_pending_promise`].
    pub fn create_cancellable_pending_promise(&mut self) -> Result<(u32, AbortHandle), OpError> {
        let handle = AbortHandle::new();
        let id = self.register_pending_promise(Some(handle.clone()))?;
        Ok((id, handle))
    }

    /// Creates a pending promise bound to an existing [`AbortHandle`] and
    /// returns its monotonically increasing id.
    ///
    /// This is the fetch-style op path: the op looks up a signal's handle
    /// from [`OpState`], clones it, and binds it here, so aborting that
    /// handle — from JavaScript via a controller op, from the owning thread,
    /// or from a worker — rejects the promise with an `AbortError` at the
    /// next `RuntimeCore::poll_event_loop`. Unlike
    /// [`Self::create_cancellable_pending_promise`], the caller owns the
    /// handle's lifetime and may share it across several promises or with a
    /// worker.
    ///
    /// # Errors
    ///
    /// Same as [`Self::create_pending_promise`].
    pub fn create_pending_promise_with_abort(
        &mut self,
        handle: AbortHandle,
    ) -> Result<u32, OpError> {
        self.register_pending_promise(Some(handle))
    }

    /// Shared registration path for async ops: validates the realm and the
    /// pending table, creates the promise, roots it with an optional abort
    /// handle, and returns its id.
    fn register_pending_promise(&mut self, abort: Option<AbortHandle>) -> Result<u32, OpError> {
        let realm = self
            .vm
            .current_realm()
            .ok_or_else(|| OpError::internal("no current realm for an async op"))?;
        let Some(pending) = self.pending.as_deref_mut() else {
            return Err(OpError::internal(
                "pending promise table is unavailable (runtime already dropped?)",
            ));
        };
        let promise = Promise::create(self.vm, realm);
        Ok(pending.register(promise, abort))
    }

    /// Marks the pending promise `promise_id` as aborted.
    ///
    /// Returns `true` when a pending, cancellable promise existed. Rejection
    /// with an `AbortError` happens on the owning thread during the next
    /// `poll_event_loop` (call this from a synchronous op so a JS-side
    /// controller can cancel an in-flight async op).
    #[must_use]
    pub fn abort_pending(&mut self, promise_id: u32) -> bool {
        self.pending
            .as_deref()
            .is_some_and(|pending| pending.abort(promise_id))
    }

    /// Handle for settling promises created by this (or any) async op later,
    /// from the owning thread or another thread.
    #[must_use]
    pub fn completion_sender(&self) -> &CompletionSender {
        self.completions
    }

    /// Name of the op being invoked.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Underlying engine VM, for ops that need to allocate JavaScript values
    /// or objects.
    #[must_use]
    pub fn vm(&self) -> &'a Vm {
        self.vm
    }

    /// Allocates a JavaScript string [`Value`] for `text` on the running VM.
    ///
    /// Ops returning text (URL getters, header values, ...) use this instead
    /// of reaching into engine types: the VM is only valid for the duration
    /// of the op call, so hand the result straight back as
    /// [`OpResult::Sync`] and never store it.
    #[must_use]
    pub fn string_value(&self, text: &str) -> Value {
        js_string_value(self.vm, text)
    }

    /// Number of arguments actually passed by JavaScript.
    #[must_use]
    pub fn argument_count(&self) -> usize {
        self.vm.argument_count()
    }

    /// Argument at `index`, or `undefined` when missing.
    #[must_use]
    pub fn arg(&self, index: usize) -> Value {
        self.vm.argument(index)
    }

    /// The `this` value of the call.
    #[must_use]
    pub fn this_value(&self) -> Value {
        self.vm.this_value()
    }

    /// Converts argument `index` to an `i32`.
    pub fn arg_i32(&self, index: usize) -> Result<i32, OpError> {
        self.arg(index)
            .to_i32(self.vm)
            .map_err(|throw| OpError::Thrown(throw.value()))
    }

    /// Converts argument `index` to a `u32`.
    pub fn arg_u32(&self, index: usize) -> Result<u32, OpError> {
        self.arg(index)
            .to_u32(self.vm)
            .map_err(|throw| OpError::Thrown(throw.value()))
    }

    /// Converts argument `index` to an `f64`.
    pub fn arg_f64(&self, index: usize) -> Result<f64, OpError> {
        self.arg(index)
            .to_double(self.vm)
            .map_err(|throw| OpError::Thrown(throw.value()))
    }

    /// Converts argument `index` to a boolean (`ToBoolean`, never throws).
    #[must_use]
    pub fn arg_bool(&self, index: usize) -> bool {
        self.arg(index).to_boolean()
    }

    /// Converts argument `index` to a UTF-8 string (`ToString`).
    pub fn arg_string(&self, index: usize) -> Result<String, OpError> {
        let utf16 = self
            .arg(index)
            .to_utf16_string(self.vm)
            .map_err(|throw| OpError::Thrown(throw.value()))?;
        Ok(Utf16View::of_string(&utf16).to_utf8())
    }

    /// Converts argument `index` to a string, treating `undefined` as `None`.
    pub fn arg_optional_string(&self, index: usize) -> Result<Option<String>, OpError> {
        let value = self.arg(index);
        if value.is_undefined() {
            return Ok(None);
        }
        let utf16 = value
            .to_utf16_string(self.vm)
            .map_err(|throw| OpError::Thrown(throw.value()))?;
        Ok(Some(Utf16View::of_string(&utf16).to_utf8()))
    }

    /// Copies the bytes of a `Uint8Array` argument into a new `Vec<u8>`.
    ///
    /// `undefined` (or a missing argument) returns `None`; an empty or
    /// out-of-bounds `Uint8Array` returns `Some(Vec::new())`, so `None` and an
    /// empty payload stay distinguishable. Any other value that is not a
    /// `Uint8Array` — including `ArrayBuffer`, `DataView`, other typed arrays
    /// and array-likes — is a `TypeError`: callers that accept a wider
    /// `BufferSource` should normalize the value in JavaScript first (the same
    /// split `sinter-web` uses for WebIDL-style buffer sources). The bytes are
    /// read on the owning thread and copied, so the result is independent of
    /// later JS mutations or buffer detaches. Out-of-bounds and detached views
    /// yield an empty vector, matching `TypedArray` byte-length semantics.
    ///
    /// # Limits
    ///
    /// The view's byte length must not exceed [`MAX_SYNC_OP_BYTES`] (64 MiB);
    /// larger views fail with a `RangeError` ([`OpError::Range`]) before any
    /// allocation, keeping a synchronous op call from forcing an unbounded
    /// host copy.
    pub fn arg_bytes(&self, index: usize) -> Result<Option<Vec<u8>>, OpError> {
        let value = self.arg(index);
        if value.is_undefined() {
            return Ok(None);
        }
        let expected = || {
            OpError::type_error(format!(
                "{}: parameter {index} must be a Uint8Array",
                self.name
            ))
        };
        if !value.is_object() {
            return Err(expected());
        }
        let Some(array) = value.as_object().downcast::<Uint8Array>() else {
            return Err(expected());
        };
        let view: &TypedArrayBase = &array;
        let witness = make_typed_array_with_buffer_witness_record(view, ArrayBufferOrder::SeqCst);
        let length = typed_array_byte_length(&witness);
        if length > MAX_SYNC_OP_BYTES {
            return Err(OpError::range_error(format!(
                "{}: parameter {index} is {length} bytes, exceeding the {MAX_SYNC_OP_BYTES} byte limit for synchronous op byte arguments",
                self.name
            )));
        }
        let marshal_start = Instant::now();
        let mut bytes = vec![0u8; length];
        if length > 0 {
            view.viewed_array_buffer()
                .copy_to(view.byte_offset(), &mut bytes);
        }
        self.record_marshal(marshal_start);
        Ok(Some(bytes))
    }

    /// Allocates a `Uint8Array` copy of `bytes` in the running realm.
    ///
    /// The bytes are copied into a fresh `ArrayBuffer`, so JavaScript may
    /// mutate its view freely. Intended for synchronous ops that return binary
    /// data (async ops should use [`CompletionValue::Bytes`]); the result is
    /// only valid for the current op call, like any [`Value`].
    ///
    /// # Errors
    ///
    /// Fails with [`OpError::Internal`] when there is no running realm or the
    /// engine cannot allocate the backing buffer.
    pub fn bytes_value(&self, bytes: &[u8]) -> Result<Value, OpError> {
        let realm = self
            .vm
            .current_realm()
            .ok_or_else(|| OpError::internal("no current realm for a bytes result"))?;
        let marshal_start = Instant::now();
        let view = Uint8Array::create(self.vm, realm, bytes.len())
            .map_err(|_| OpError::internal("failed to allocate a Uint8Array result"))?;
        view.viewed_array_buffer().overwrite(0, bytes);
        self.record_marshal(marshal_start);
        Ok(Value::from_object(view.upcast::<Object>()))
    }
}

/// Table of registered ops for one runtime core.
#[derive(Default)]
pub struct OpRegistry {
    descriptors: Vec<OpDescriptor>,
    index: HashMap<&'static str, usize>,
}

impl OpRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers one op.
    ///
    /// # Errors
    ///
    /// Fails when the name is empty or already registered; the registry is
    /// left unchanged on failure.
    pub fn register(&mut self, descriptor: OpDescriptor) -> Result<usize, SinterError> {
        self.register_all(std::iter::once(descriptor))
            .map(|indices| indices[0])
    }

    /// Registers a batch atomically: either every op is added or none is.
    ///
    /// # Errors
    ///
    /// Fails on an empty name, a duplicate within the batch, or a name that is
    /// already registered.
    pub fn register_all(
        &mut self,
        descriptors: impl IntoIterator<Item = OpDescriptor>,
    ) -> Result<Vec<usize>, SinterError> {
        let batch: Vec<OpDescriptor> = descriptors.into_iter().collect();
        let mut seen: HashMap<&'static str, ()> = HashMap::with_capacity(batch.len());
        for descriptor in &batch {
            if descriptor.name.is_empty() {
                return Err(SinterError::EmptyOpName);
            }
            if self.index.contains_key(descriptor.name) || seen.contains_key(descriptor.name) {
                return Err(SinterError::DuplicateOp {
                    op: descriptor.name,
                });
            }
            seen.insert(descriptor.name, ());
        }
        let mut indices = Vec::with_capacity(batch.len());
        for descriptor in batch {
            let index = self.descriptors.len();
            self.index.insert(descriptor.name, index);
            self.descriptors.push(descriptor);
            indices.push(index);
        }
        Ok(indices)
    }

    /// Removes every op registered at or after `len`, restoring the registry
    /// to the state it had when [`Self::len`] returned `len`.
    ///
    /// Used to roll back a failed extension registration. The monotonic op
    /// indices of earlier entries are unchanged; names removed here become
    /// registrable again.
    ///
    /// # Panics
    ///
    /// Panics when `len` is greater than the current op count, which would
    /// indicate a caller bug rather than a runtime condition.
    pub fn rollback_to(&mut self, len: usize) {
        assert!(
            len <= self.descriptors.len(),
            "rollback_to({len}) exceeds registered op count {}",
            self.descriptors.len()
        );
        for descriptor in self.descriptors.drain(len..) {
            self.index.remove(descriptor.name);
        }
    }

    /// Looks up an op by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&OpDescriptor> {
        let &index = self.index.get(name)?;
        self.descriptors.get(index)
    }

    /// Looks up an op by registration index.
    #[must_use]
    pub fn get_by_index(&self, index: usize) -> Option<&OpDescriptor> {
        self.descriptors.get(index)
    }

    /// All descriptors in registration order.
    #[must_use]
    pub fn descriptors(&self) -> &[OpDescriptor] {
        &self.descriptors
    }

    /// Number of registered ops.
    #[must_use]
    pub fn len(&self) -> usize {
        self.descriptors.len()
    }

    /// Whether no op is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.descriptors.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noop(_: &mut OpState, _: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
        Ok(OpResult::Sync(Value::UNDEFINED))
    }

    #[test]
    fn register_lookup_and_order() {
        let mut registry = OpRegistry::new();
        assert!(registry.is_empty());
        let a = registry.register(OpDescriptor::sync("op_a", noop)).unwrap();
        let b = registry
            .register(OpDescriptor::asynchronous("op_b", noop))
            .unwrap();
        assert_eq!((a, b), (0, 1));
        assert_eq!(registry.get("op_a").unwrap().name, "op_a");
        assert!(registry.get("op_b").unwrap().is_async);
        assert_eq!(registry.get_by_index(1).unwrap().name, "op_b");
        assert_eq!(registry.descriptors().len(), 2);
        assert!(registry.get("missing").is_none());
    }

    #[test]
    fn duplicate_and_empty_names_are_rejected_atomically() {
        let mut registry = OpRegistry::new();
        registry.register(OpDescriptor::sync("op_a", noop)).unwrap();

        let err = registry
            .register(OpDescriptor::sync("op_a", noop))
            .unwrap_err();
        assert!(matches!(err, SinterError::DuplicateOp { op: "op_a" }));
        assert_eq!(registry.len(), 1);

        let err = registry
            .register_all([
                OpDescriptor::sync("op_new", noop),
                OpDescriptor::sync("op_new", noop),
            ])
            .unwrap_err();
        assert!(matches!(err, SinterError::DuplicateOp { op: "op_new" }));
        // Atomic: nothing from the failed batch was added.
        assert!(registry.get("op_new").is_none());
        assert_eq!(registry.len(), 1);

        let err = registry.register(OpDescriptor::sync("", noop)).unwrap_err();
        assert!(matches!(err, SinterError::EmptyOpName));
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn rollback_to_removes_tail_ops_and_frees_their_names() {
        let mut registry = OpRegistry::new();
        registry
            .register(OpDescriptor::sync("op_keep", noop))
            .unwrap();
        let added = registry
            .register_all([
                OpDescriptor::sync("op_cancel", noop),
                OpDescriptor::sync("op_retry", noop),
            ])
            .unwrap();
        assert_eq!(added, vec![1, 2]);
        assert_eq!(registry.len(), 3);

        registry.rollback_to(1);
        assert_eq!(registry.len(), 1);
        assert!(registry.get("op_keep").is_some());
        assert!(registry.get("op_cancel").is_none());
        assert!(registry.get("op_retry").is_none());
        assert!(registry.get_by_index(1).is_none());

        // Names from the rolled-back batch can be registered again and get
        // the next sequential index.
        let again = registry
            .register_all([
                OpDescriptor::sync("op_cancel", noop),
                OpDescriptor::sync("op_retry", noop),
            ])
            .unwrap();
        assert_eq!(again, vec![1, 2]);
        assert_eq!(registry.len(), 3);
    }

    #[test]
    #[should_panic(expected = "exceeds registered op count")]
    fn rollback_to_rejects_len_past_the_end() {
        let mut registry = OpRegistry::new();
        registry.rollback_to(1);
    }
}
