//! Pending promises and cross-thread completion messages for asynchronous ops.
//!
//! An async op creates a pending promise with
//! [`OpInvocation::create_pending_promise`](crate::OpInvocation::create_pending_promise)
//! (or the cancellable variant) and returns [`OpResult::Async`](crate::OpResult::Async).
//! Completion happens later, possibly from a worker thread, through a
//! [`CompletionSender`]:
//!
//! * the sender is `Send + Clone` and carries only plain Rust data
//!   ([`CompletionValue`] / [`CompletionError`]), never a GC handle;
//! * messages queue in a **bounded** channel. `fulfill`/`reject` block when
//!   the queue is full (backpressure: the producer slows down instead of the
//!   runtime growing without bound) and are therefore only safe off the
//!   owning thread; `try_fulfill`/`try_reject` never block and return
//!   [`CompletionSendError::Full`] instead;
//! * messages are drained by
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

use crossbeam_channel::{Receiver, Sender, TrySendError};
use sinter_libjs::api::{CellRoot, Gc, Promise, Value};

use crate::abort::AbortHandle;

/// Capacity of the completion channel of one runtime.
///
/// Bounded so a producer that outpaces the owning thread applies backpressure
/// instead of growing memory without limit. The value comfortably exceeds one
/// poll's timer budget (the event loop fires at most 1024 timers per poll),
/// so normal poll loops drain a full queue in a single pass.
const COMPLETION_CHANNEL_CAPACITY: usize = 1024;

/// Plain JavaScript-visible value that a worker thread may send back to an
/// async op's promise.
///
/// The enum deliberately excludes object references and symbols: those are GC
/// handles that must stay on the owning thread. Extensions that need richer
/// payloads define ops to decode `String`/`Bytes` on the owning thread.
///
/// `Bytes` is the binary payload variant: it was added after the initial
/// string/number set, which is a breaking change for external exhaustive
/// `match`es on this public enum (the workspace version is still pre-1.0).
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
    /// JavaScript `Uint8Array` over a copy of these bytes.
    ///
    /// When the completion is drained on the owning thread the payload is
    /// copied into a fresh `ArrayBuffer` behind a `Uint8Array` view, so the
    /// JS value owns its memory independently and the worker's buffer can be
    /// reused or dropped immediately. `Bytes` itself is cheap to clone and
    /// slice while it is in flight on the completion channel.
    Bytes(bytes::Bytes),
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
    /// Reject with an `AbortError` (for example because the operation was
    /// cancelled and the worker observed it before completing).
    Abort(String),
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

    /// Creates an `AbortError` rejection.
    pub fn abort(message: impl Into<String>) -> Self {
        Self::Abort(message.into())
    }
}

/// One completion message drained by the owning thread.
#[derive(Debug)]
pub(crate) struct OpCompletion {
    pub(crate) promise_id: u32,
    pub(crate) result: Result<CompletionValue, CompletionError>,
}

/// Failure while sending a completion.
///
/// `Full` is the backpressure signal: the queue has reached its capacity and
/// the sender should retry later (or slow down). `Closed` means the runtime
/// was dropped and no completion will ever be read again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CompletionSendError {
    /// The runtime has been dropped; its receiver is gone.
    #[error("runtime completion channel is closed")]
    Closed,
    /// The bounded queue is full; retry after the owning thread polled.
    #[error("runtime completion channel is full")]
    Full,
}

impl CompletionSendError {
    /// Whether the failure was a full queue (as opposed to a closed channel).
    #[must_use]
    pub const fn is_full(&self) -> bool {
        matches!(self, Self::Full)
    }

    /// Whether the channel is closed for good (the runtime was dropped).
    #[must_use]
    pub const fn is_closed(&self) -> bool {
        matches!(self, Self::Closed)
    }
}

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
    /// Blocks while the bounded queue is full (backpressure), so this is only
    /// safe off the owning thread; on the owning thread use
    /// [`Self::try_fulfill`]. The promise settles during the next
    /// `poll_event_loop`.
    ///
    /// # Errors
    ///
    /// Fails with [`CompletionSendError::Closed`] when the runtime has been
    /// dropped and its receiver is gone.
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
            .map_err(|_| CompletionSendError::Closed)
    }

    /// Rejects `promise_id` with `error`.
    ///
    /// Blocking like [`Self::fulfill`]; prefer [`Self::try_reject`] on the
    /// owning thread.
    ///
    /// # Errors
    ///
    /// Fails with [`CompletionSendError::Closed`] when the runtime has been
    /// dropped.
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
            .map_err(|_| CompletionSendError::Closed)
    }

    /// Non-blocking variant of [`Self::fulfill`].
    ///
    /// # Errors
    ///
    /// Returns [`CompletionSendError::Full`] when the bounded queue has
    /// reached its capacity, and [`CompletionSendError::Closed`] when the
    /// runtime has been dropped.
    pub fn try_fulfill(
        &self,
        promise_id: u32,
        value: CompletionValue,
    ) -> Result<(), CompletionSendError> {
        self.try_send(promise_id, Ok(value))
    }

    /// Non-blocking variant of [`Self::reject`].
    ///
    /// # Errors
    ///
    /// Same as [`Self::try_fulfill`].
    pub fn try_reject(
        &self,
        promise_id: u32,
        error: CompletionError,
    ) -> Result<(), CompletionSendError> {
        self.try_send(promise_id, Err(error))
    }

    fn try_send(
        &self,
        promise_id: u32,
        result: Result<CompletionValue, CompletionError>,
    ) -> Result<(), CompletionSendError> {
        match self.tx.try_send(OpCompletion { promise_id, result }) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(CompletionSendError::Full),
            Err(TrySendError::Disconnected(_)) => Err(CompletionSendError::Closed),
        }
    }

    /// Number of completions queued and not yet drained.
    #[must_use]
    pub fn queued_count(&self) -> usize {
        self.tx.len()
    }
}

/// One entry of the pending-promise table.
pub(crate) struct PendingEntry {
    pub(crate) root: CellRoot<Promise>,
    /// Present when the op registered the promise as cancellable.
    pub(crate) abort: Option<AbortHandle>,
}

/// Rooted promises waiting for a completion message.
pub(crate) struct PendingPromises {
    next_id: u32,
    entries: HashMap<u32, PendingEntry>,
    /// Number of entries that carry an `AbortHandle`. Entries without one can
    /// never be aborted, so `take_aborted` skips scanning entirely while this
    /// is zero (the common case when only non-cancellable async ops are in
    /// flight).
    cancellable: usize,
}

impl PendingPromises {
    pub(crate) fn new() -> Self {
        Self {
            next_id: 1,
            entries: HashMap::new(),
            cancellable: 0,
        }
    }

    /// Roots `promise` and returns its monotonically increasing id.
    ///
    /// Passing an [`AbortHandle`] makes the promise cancellable: aborting the
    /// handle marks the entry for an `AbortError` rejection at the next poll.
    pub(crate) fn register(&mut self, promise: Gc<Promise>, abort: Option<AbortHandle>) -> u32 {
        let id = self.next_id;
        self.next_id = id
            .checked_add(1)
            .expect("pending promise id space exhausted (more than u32::MAX async ops)");
        if abort.is_some() {
            self.cancellable += 1;
        }
        self.entries.insert(
            id,
            PendingEntry {
                root: CellRoot::new(promise),
                abort,
            },
        );
        id
    }

    /// JavaScript promise value for `id`, if still pending.
    pub(crate) fn value_of(&self, id: u32) -> Option<Value> {
        self.entries
            .get(&id)
            .map(|entry| Value::from_object(entry.root.cell()))
    }

    /// Removes and returns the root for `id`, releasing the table borrow
    /// before the caller settles the promise (which may run user code).
    pub(crate) fn take(&mut self, id: u32) -> Option<CellRoot<Promise>> {
        let entry = self.entries.remove(&id)?;
        if entry.abort.is_some() {
            self.cancellable -= 1;
        }
        Some(entry.root)
    }

    /// Marks the pending promise `id` as aborted.
    ///
    /// Returns `true` when a pending, cancellable entry existed. The entry
    /// stays in the table; the owning thread rejects it with an `AbortError`
    /// during the next `poll_event_loop`.
    pub(crate) fn abort(&self, id: u32) -> bool {
        match self.entries.get(&id).and_then(|entry| entry.abort.as_ref()) {
            Some(handle) => {
                handle.abort();
                true
            }
            None => false,
        }
    }

    /// Removes every pending promise whose abort handle is set and returns
    /// them for rejection on the owning thread.
    ///
    /// One pass over the table (no intermediate id vector). With no
    /// cancellable entries in flight the scan is skipped altogether; a
    /// non-empty cancellable set is still scanned once per poll because
    /// handles can be flipped through any clone (worker or JS op) without a
    /// notification hook back into this table.
    pub(crate) fn take_aborted(&mut self) -> Vec<(u32, CellRoot<Promise>)> {
        if self.cancellable == 0 {
            return Vec::new();
        }
        let aborted: Vec<(u32, CellRoot<Promise>)> = self
            .entries
            .extract_if(|_, entry| entry.abort.as_ref().is_some_and(AbortHandle::is_aborted))
            .map(|(id, entry)| (id, entry.root))
            .collect();
        // Every extracted entry carried an abort handle.
        self.cancellable -= aborted.len();
        aborted
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Shared handle stored by `RuntimeCore` and held weakly by op captures.
pub(crate) type SharedPendingPromises = Rc<RefCell<PendingPromises>>;

/// Creates the promise table and the bounded completion channel used by one
/// runtime.
pub(crate) fn create_channel() -> (
    SharedPendingPromises,
    CompletionSender,
    Receiver<OpCompletion>,
) {
    let pending: SharedPendingPromises = Rc::new(RefCell::new(PendingPromises::new()));
    let (tx, rx) = crossbeam_channel::bounded(COMPLETION_CHANNEL_CAPACITY);
    (pending, CompletionSender::new(tx), rx)
}

/// Weak handle used by op captures so they never keep GC roots alive.
pub(crate) fn weak(pending: &SharedPendingPromises) -> Weak<RefCell<PendingPromises>> {
    Rc::downgrade(pending)
}

/// Non-blocking receive used by the owning thread.
///
/// `Disconnected` is treated like `Empty` because crossbeam still yields
/// queued messages after disconnect; `try_recv` only reports it once the
/// queue is drained, which means there is nothing left to settle.
pub(crate) fn try_recv(receiver: &Receiver<OpCompletion>) -> Option<OpCompletion> {
    receiver.try_recv().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn try_send_applies_backpressure_at_capacity() {
        let (_pending, sender, rx) = create_channel();

        // Fill exactly to capacity, then one more must be rejected as Full.
        for id in 1..=(COMPLETION_CHANNEL_CAPACITY as u32) {
            assert_eq!(
                sender.try_fulfill(id, CompletionValue::Int(id as i32)),
                Ok(()),
                "id {id} should fit in the bounded queue"
            );
        }
        let error = sender
            .try_fulfill(0, CompletionValue::Undefined)
            .expect_err("queue is full");
        assert_eq!(error, CompletionSendError::Full);
        assert!(error.is_full());
        assert!(!error.is_closed());

        // Draining frees capacity again.
        let drained = std::iter::from_fn(|| try_recv(&rx)).count();
        assert_eq!(drained, COMPLETION_CHANNEL_CAPACITY);
        assert_eq!(sender.try_fulfill(0, CompletionValue::Undefined), Ok(()));
    }

    #[test]
    fn closed_channel_reports_closed_for_both_send_kinds() {
        let (_pending, sender, rx) = create_channel();
        drop(rx);
        assert_eq!(
            sender.try_fulfill(1, CompletionValue::Undefined),
            Err(CompletionSendError::Closed)
        );
        assert_eq!(
            sender.reject(1, CompletionError::message("late")),
            Err(CompletionSendError::Closed)
        );
        assert!(CompletionSendError::Closed.is_closed());
        assert!(!CompletionSendError::Closed.is_full());
    }

    #[test]
    fn blocking_send_carries_values_and_errors_in_order() {
        let (_pending, sender, rx) = create_channel();
        sender
            .fulfill(7, CompletionValue::String("ok".to_owned()))
            .expect("queue has room");
        sender
            .reject(9, CompletionError::Abort("cancelled".to_owned()))
            .expect("queue has room");
        assert_eq!(sender.queued_count(), 2);

        let first = try_recv(&rx).expect("first message");
        assert_eq!(first.promise_id, 7);
        assert_eq!(first.result, Ok(CompletionValue::String("ok".to_owned())));
        let second = try_recv(&rx).expect("second message");
        assert_eq!(
            second.result,
            Err(CompletionError::Abort("cancelled".to_owned()))
        );
        assert!(try_recv(&rx).is_none());
    }
}
