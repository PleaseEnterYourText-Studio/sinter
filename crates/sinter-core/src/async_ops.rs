//! Pending promises and cross-thread completion messages for asynchronous ops.
//!
//! An async op creates a pending promise with
//! [`OpInvocation::create_pending_promise`](crate::OpInvocation::create_pending_promise)
//! and returns [`OpResult::Async`](crate::OpResult::Async). Completion happens
//! later, possibly from a worker thread, through a [`CompletionSender`]:
//!
//! * the sender is `Send + Clone` and carries only plain Rust data
//!   ([`CompletionValue`] / [`CompletionError`]), never a GC handle;
//! * messages queue in a channel drained by
//!   [`RuntimeCore::poll_event_loop`](crate::RuntimeCore::poll_event_loop) on
//!   the owning thread, which settles the promise and drains microtasks.
//!
//! Pending promises are rooted with [`CellRoot`] for exactly as long as they
//! are pending. `RuntimeCore` keeps the only strong owner of the table, so all
//! roots are released before the VM is destroyed; op captures hold a
//! [`Weak`] and can no longer create promises once the runtime is gone.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::mpsc::{self, Receiver, Sender};

use sinter_libjs::api::{CellRoot, Gc, Promise, Value};

/// Plain JavaScript-visible value that a worker thread may send back to an
/// async op's promise.
///
/// The enum deliberately excludes object references and symbols: those are GC
/// handles that must stay on the owning thread. Extensions that need richer
/// payloads define ops to decode `String`/`Vec<u8>` on the owning thread.
#[derive(Clone, Debug, PartialEq)]
pub enum CompletionValue {
    /// JavaScript `undefined`.
    Undefined,
    /// JavaScript `null`.
    Null,
    /// JavaScript boolean.
    Bool(bool),
    /// JavaScript number representable as `i32`.
    Int(i32),
    /// JavaScript number as `f64`.
    Float(f64),
    /// JavaScript string.
    String(String),
}

/// Error delivered to a rejected promise by an async op.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompletionError {
    /// Reject with a `TypeError`.
    Type(String),
    /// Reject with a `RangeError`.
    Range(String),
    /// Reject with a generic `Error`.
    Message(String),
}

impl CompletionError {
    /// Creates a `TypeError` rejection.
    pub fn type_error(message: impl Into<String>) -> Self {
        Self::Type(message.into())
    }

    /// Creates a `RangeError` rejection.
    pub fn range_error(message: impl Into<String>) -> Self {
        Self::Range(message.into())
    }

    /// Creates a generic `Error` rejection.
    pub fn message(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }
}

/// One completion message drained by the owning thread.
#[derive(Debug)]
pub(crate) struct OpCompletion {
    pub(crate) promise_id: u32,
    pub(crate) result: Result<CompletionValue, CompletionError>,
}

/// Failure while sending a completion (the runtime was dropped).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("runtime completion channel is closed")]
pub struct CompletionSendError;

/// `Send + Clone` handle used by async ops (or worker threads) to settle a
/// pending promise.
#[derive(Clone, Debug)]
pub struct CompletionSender {
    tx: Sender<OpCompletion>,
}

impl CompletionSender {
    pub(crate) fn new(tx: Sender<OpCompletion>) -> Self {
        Self { tx }
    }

    /// Resolves `promise_id` with `value`.
    ///
    /// The promise settles on the owning thread during the next
    /// `poll_event_loop`; calling this method never touches the engine.
    ///
    /// # Errors
    ///
    /// Fails when the runtime has been dropped and its receiver is gone.
    pub fn fulfill(
        &self,
        promise_id: u32,
        value: CompletionValue,
    ) -> Result<(), CompletionSendError> {
        self.tx
            .send(OpCompletion {
                promise_id,
                result: Ok(value),
            })
            .map_err(|_| CompletionSendError)
    }

    /// Rejects `promise_id` with `error`.
    ///
    /// # Errors
    ///
    /// Fails when the runtime has been dropped and its receiver is gone.
    pub fn reject(
        &self,
        promise_id: u32,
        error: CompletionError,
    ) -> Result<(), CompletionSendError> {
        self.tx
            .send(OpCompletion {
                promise_id,
                result: Err(error),
            })
            .map_err(|_| CompletionSendError)
    }
}

/// Rooted promises waiting for a completion message.
pub(crate) struct PendingPromises {
    next_id: u32,
    entries: HashMap<u32, CellRoot<Promise>>,
}

impl PendingPromises {
    pub(crate) fn new() -> Self {
        Self {
            next_id: 1,
            entries: HashMap::new(),
        }
    }

    /// Roots `promise` and returns its monotonically increasing id.
    pub(crate) fn register(&mut self, promise: Gc<Promise>) -> u32 {
        let id = self.next_id;
        self.next_id = id
            .checked_add(1)
            .expect("pending promise id space exhausted (more than u32::MAX async ops)");
        self.entries.insert(id, CellRoot::new(promise));
        id
    }

    /// JavaScript promise value for `id`, if still pending.
    pub(crate) fn value_of(&self, id: u32) -> Option<Value> {
        self.entries
            .get(&id)
            .map(|root| Value::from_object(root.cell()))
    }

    /// Removes and returns the root for `id`, releasing the table borrow
    /// before the caller settles the promise (which may run user code).
    pub(crate) fn take(&mut self, id: u32) -> Option<CellRoot<Promise>> {
        self.entries.remove(&id)
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Shared handle stored by `RuntimeCore` and held weakly by op captures.
pub(crate) type SharedPendingPromises = Rc<RefCell<PendingPromises>>;

/// Creates the promise table and the completion channel used by one runtime.
pub(crate) fn create_channel() -> (
    SharedPendingPromises,
    CompletionSender,
    Receiver<OpCompletion>,
) {
    let pending: SharedPendingPromises = Rc::new(RefCell::new(PendingPromises::new()));
    let (tx, rx) = mpsc::channel();
    (pending, CompletionSender::new(tx), rx)
}

/// Weak handle used by op captures so they never keep GC roots alive.
pub(crate) fn weak(pending: &SharedPendingPromises) -> Weak<RefCell<PendingPromises>> {
    Rc::downgrade(pending)
}

/// Non-blocking receive used by the owning thread.
pub(crate) fn try_recv(receiver: &Receiver<OpCompletion>) -> Option<OpCompletion> {
    receiver.try_recv().ok()
}
