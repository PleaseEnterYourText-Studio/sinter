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
//! * messages queue in a **bounded** channel (a `Mutex` + two `Condvar`s).
//!   `fulfill`/`reject` block when the queue is full (backpressure: the
//!   producer slows down instead of the runtime growing without bound) and
//!   are therefore only safe off the owning thread;
//!   `try_fulfill`/`try_reject` never block and return
//!   [`CompletionSendError::Full`] instead. A message's `queued_at` timestamp
//!   is taken only once a queue slot is available, so `RuntimeMetrics::queue_wait`
//!   measures queue residence and not producer-side backpressure;
//! * the sender records the owning thread at creation. `fulfill`/`reject`
//!   called on that thread never block: they fall back to the non-blocking
//!   path and report [`CompletionSendError::OwnerThread`] when the queue is
//!   full (the owning thread must return to `poll_event_loop` to drain, so
//!   blocking there would deadlock). Off the owning thread they still block
//!   for backpressure;
//! * messages are drained by
//!   [`RuntimeCore::poll_event_loop`](crate::RuntimeCore::poll_event_loop) on
//!   the owning thread, which settles the promise and drains microtasks.
//!
//! Pending promises are rooted with [`CellRoot`] for exactly as long as they
//! are pending. `RuntimeCore` keeps the only strong owner of the table, so all
//! roots are released before the VM is destroyed; op captures hold a
//! [`Weak`] and can no longer create promises once the runtime is gone.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::{Rc, Weak};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;
use std::time::Instant;

use sinter_libjs::api::{CellRoot, Gc, Promise, Value};

use crate::abort::AbortHandle;
use crate::permissions::PermissionDenied;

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
    /// Reject with a `PermissionDenied` error carrying the structured denial
    /// (for example when a redirect hop fails the network policy check).
    PermissionDenied(PermissionDenied),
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

    /// Creates a `PermissionDenied` rejection.
    pub fn permission_denied(denied: PermissionDenied) -> Self {
        Self::PermissionDenied(denied)
    }
}

/// One completion message drained by the owning thread.
#[derive(Debug)]
pub(crate) struct OpCompletion {
    pub(crate) promise_id: u32,
    pub(crate) result: Result<CompletionValue, CompletionError>,
    /// When the message was enqueued; used by `RuntimeMetrics::queue_wait`
    /// (`poll_event_loop` subtracts this from the drain time).
    pub(crate) queued_at: Option<std::time::Instant>,
}

impl OpCompletion {
    fn new(promise_id: u32, result: Result<CompletionValue, CompletionError>) -> Self {
        Self {
            promise_id,
            result,
            queued_at: Some(Instant::now()),
        }
    }
}

/// Bounded FIFO completion queue shared by [`CompletionSender`] and
/// [`CompletionReceiver`].
///
/// A hand-written `Mutex` + two `Condvar`s instead of a channel crate so the
/// enqueue timestamp can be taken *after* a blocking send has waited for a
/// slot: `RuntimeMetrics::queue_wait` measures queue residence only, not
/// producer backpressure. Single consumer (the owning thread); any number of
/// producer threads.
struct CompletionChannel {
    state: Mutex<ChannelState>,
    not_empty: Condvar,
    not_full: Condvar,
}

struct ChannelState {
    queue: VecDeque<OpCompletion>,
    closed: bool,
}

impl CompletionChannel {
    fn lock(&self) -> MutexGuard<'_, ChannelState> {
        // A panic while holding the lock cannot leave the queue in a state
        // that violates its invariants (push/pop/close are single steps).
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn try_push_locked(
        state: &mut ChannelState,
        promise_id: u32,
        result: Result<CompletionValue, CompletionError>,
    ) -> Result<(), CompletionSendError> {
        if state.closed {
            return Err(CompletionSendError::Closed);
        }
        if state.queue.len() >= COMPLETION_CHANNEL_CAPACITY {
            return Err(CompletionSendError::Full);
        }
        state.queue.push_back(OpCompletion::new(promise_id, result));
        Ok(())
    }
}

/// Owning-thread end of the completion queue.
///
/// Dropping it marks the queue closed (waking any blocked producers with
/// [`CompletionSendError::Closed`]); this mirrors the disconnect behaviour of
/// a channel receiver when the runtime is dropped.
pub(crate) struct CompletionReceiver {
    channel: Arc<CompletionChannel>,
}

impl CompletionReceiver {
    /// Non-blocking pop; `None` when the queue is empty.
    pub(crate) fn try_recv(&self) -> Option<OpCompletion> {
        let popped = {
            let mut state = self.channel.lock();
            state.queue.pop_front()
        };
        if popped.is_some() {
            self.channel.not_full.notify_one();
        }
        popped
    }

    /// Waits up to `timeout` for a completion.
    pub(crate) fn recv_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> Result<OpCompletion, RecvTimeoutError> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(|| Instant::now() + std::time::Duration::from_secs(60 * 60 * 24 * 365));
        let mut state = self.channel.lock();
        loop {
            if let Some(completion) = state.queue.pop_front() {
                drop(state);
                self.channel.not_full.notify_one();
                return Ok(completion);
            }
            if state.closed {
                return Err(RecvTimeoutError::Disconnected);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(RecvTimeoutError::Timeout);
            }
            let wait = deadline.saturating_duration_since(now);
            let (next, _) = self
                .channel
                .not_empty
                .wait_timeout(state, wait)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
        }
    }
}

impl Drop for CompletionReceiver {
    fn drop(&mut self) {
        {
            let mut state = self.channel.lock();
            state.closed = true;
        }
        self.channel.not_empty.notify_all();
        self.channel.not_full.notify_all();
    }
}

/// Result of [`CompletionReceiver::recv_timeout`].
pub(crate) enum RecvTimeoutError {
    Timeout,
    Disconnected,
}

/// Failure while sending a completion.
///
/// `Full` is the backpressure signal from the non-blocking senders
/// (`try_fulfill`/`try_reject`): the queue has reached its capacity and the
/// caller should retry later (or slow down). `OwnerThread` is the same signal
/// from the blocking `fulfill`/`reject` entry points when they are called on
/// the owning thread: those entry points never block on their own thread, so
/// the caller must return to `poll_event_loop` before retrying. `Closed`
/// means the runtime was dropped and no completion will ever be read again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CompletionSendError {
    /// The runtime has been dropped; its receiver is gone.
    #[error("runtime completion channel is closed")]
    Closed,
    /// The bounded queue is full; retry after the owning thread polled.
    #[error("runtime completion channel is full")]
    Full,
    /// `fulfill`/`reject` was called on the owning thread while the bounded
    /// queue was full; it refused to block (that would deadlock the runtime)
    /// and the caller must poll the event loop before retrying.
    #[error("runtime completion channel is full and the caller is the owning thread")]
    OwnerThread,
}

impl CompletionSendError {
    /// Whether the failure was a full queue (as opposed to a closed channel
    /// or the owning-thread guard).
    #[must_use]
    pub const fn is_full(&self) -> bool {
        matches!(self, Self::Full)
    }

    /// Whether the send was refused because the caller is the owning thread
    /// and blocking would deadlock the runtime.
    #[must_use]
    pub const fn is_owner_thread(&self) -> bool {
        matches!(self, Self::OwnerThread)
    }

    /// Whether the channel is closed for good (the runtime was dropped).
    #[must_use]
    pub const fn is_closed(&self) -> bool {
        matches!(self, Self::Closed)
    }
}

/// `Send + Clone` handle used by async ops (or worker threads) to settle a
/// pending promise.
///
/// The handle remembers the thread that created it (the runtime's owning
/// thread). See [`Self::is_owner_thread`] and [`Self::fulfill`].
#[derive(Clone)]
pub struct CompletionSender {
    channel: Arc<CompletionChannel>,
    /// Thread that created the runtime; `fulfill`/`reject` fall back to a
    /// non-blocking send when called from here.
    owner: ThreadId,
}

impl std::fmt::Debug for CompletionSender {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CompletionSender")
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}

impl CompletionSender {
    fn new(channel: Arc<CompletionChannel>) -> Self {
        Self {
            channel,
            owner: std::thread::current().id(),
        }
    }

    /// Whether the caller is the runtime's owning thread.
    ///
    /// The owning thread must never block on the completion channel: the
    /// only consumer is its own `poll_event_loop`. On that thread
    /// [`Self::fulfill`] and [`Self::reject`] degrade to non-blocking sends
    /// and report [`CompletionSendError::OwnerThread`] when the queue is
    /// full; worker threads keep blocking for backpressure.
    #[must_use]
    pub fn is_owner_thread(&self) -> bool {
        std::thread::current().id() == self.owner
    }

    /// Resolves `promise_id` with `value`.
    ///
    /// Off the owning thread this blocks while the bounded queue is full
    /// (backpressure). When called on the owning thread it never blocks: it
    /// tries a non-blocking send and returns [`CompletionSendError::OwnerThread`]
    /// when the queue is full, so the runtime cannot deadlock waiting for
    /// itself to poll. The promise settles during the next `poll_event_loop`.
    ///
    /// # Errors
    ///
    /// Fails with [`CompletionSendError::Closed`] when the runtime has been
    /// dropped and its receiver is gone, or with
    /// [`CompletionSendError::OwnerThread`] when called on the owning thread
    /// with a full queue.
    pub fn fulfill(
        &self,
        promise_id: u32,
        value: CompletionValue,
    ) -> Result<(), CompletionSendError> {
        self.send(promise_id, Ok(value))
    }

    /// Rejects `promise_id` with `error`.
    ///
    /// Blocking off the owning thread like [`Self::fulfill`]; on the owning
    /// thread it never blocks and reports
    /// [`CompletionSendError::OwnerThread`] when the queue is full.
    ///
    /// # Errors
    ///
    /// Same as [`Self::fulfill`].
    pub fn reject(
        &self,
        promise_id: u32,
        error: CompletionError,
    ) -> Result<(), CompletionSendError> {
        self.send(promise_id, Err(error))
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
        let outcome = {
            let mut state = self.channel.lock();
            CompletionChannel::try_push_locked(&mut state, promise_id, result)
        };
        if outcome.is_ok() {
            self.channel.not_empty.notify_one();
        }
        outcome
    }

    /// Blocking send for worker threads; non-blocking fallback on the owning
    /// thread, where blocking would deadlock the runtime.
    fn send(
        &self,
        promise_id: u32,
        result: Result<CompletionValue, CompletionError>,
    ) -> Result<(), CompletionSendError> {
        if self.is_owner_thread() {
            return match self.try_send(promise_id, result) {
                Ok(()) => Ok(()),
                Err(CompletionSendError::Full) => Err(CompletionSendError::OwnerThread),
                Err(error) => Err(error),
            };
        }
        let mut state = self.channel.lock();
        while !state.closed && state.queue.len() >= COMPLETION_CHANNEL_CAPACITY {
            state = self
                .channel
                .not_full
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        if state.closed {
            return Err(CompletionSendError::Closed);
        }
        // Timestamp taken only now that a slot is available: time spent
        // blocked for backpressure is producer wait, not queue wait.
        state.queue.push_back(OpCompletion::new(promise_id, result));
        drop(state);
        self.channel.not_empty.notify_one();
        Ok(())
    }

    /// Number of completions queued and not yet drained.
    #[must_use]
    pub fn queued_count(&self) -> usize {
        self.channel.lock().queue.len()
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

    /// Monotonic id that the next [`Self::register`] call will receive.
    ///
    /// Used as a watermark for registration rollback: every promise
    /// registered afterwards has an id at or above this value.
    pub(crate) fn id_watermark(&self) -> u32 {
        self.next_id
    }

    /// Removes every pending promise registered with an id at or above
    /// `first_id` and returns their roots so the caller releases them after
    /// the table borrow ends.
    ///
    /// Used to roll back an async op started by an extension registration
    /// that failed. Ids are not rewound, and completions that arrive later
    /// for a removed id are ignored by settlement (`take` returns `None`).
    /// Cancellable entries have their [`AbortHandle`] aborted first so
    /// cooperating workers stop early.
    pub(crate) fn rollback_from(&mut self, first_id: u32) -> Vec<CellRoot<Promise>> {
        let removed: Vec<(u32, PendingEntry)> =
            self.entries.extract_if(|id, _| *id >= first_id).collect();
        for (_, entry) in &removed {
            if entry.abort.is_some() {
                self.cancellable -= 1;
            }
            if let Some(abort) = &entry.abort {
                abort.abort();
            }
        }
        removed.into_iter().map(|(_, entry)| entry.root).collect()
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Shared handle stored by `RuntimeCore` and held weakly by op captures.
pub(crate) type SharedPendingPromises = Rc<RefCell<PendingPromises>>;

/// Creates the promise table and the bounded completion queue used by one
/// runtime.
pub(crate) fn create_channel() -> (SharedPendingPromises, CompletionSender, CompletionReceiver) {
    let pending: SharedPendingPromises = Rc::new(RefCell::new(PendingPromises::new()));
    let channel = Arc::new(CompletionChannel {
        state: Mutex::new(ChannelState {
            queue: VecDeque::with_capacity(COMPLETION_CHANNEL_CAPACITY),
            closed: false,
        }),
        not_empty: Condvar::new(),
        not_full: Condvar::new(),
    });
    let sender = CompletionSender::new(Arc::clone(&channel));
    (pending, sender, CompletionReceiver { channel })
}

/// Weak handle used by op captures so they never keep GC roots alive.
pub(crate) fn weak(pending: &SharedPendingPromises) -> Weak<RefCell<PendingPromises>> {
    Rc::downgrade(pending)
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
        let drained = std::iter::from_fn(|| rx.try_recv()).count();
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

        let first = rx.try_recv().expect("first message");
        assert_eq!(first.promise_id, 7);
        assert_eq!(first.result, Ok(CompletionValue::String("ok".to_owned())));
        let second = rx.try_recv().expect("second message");
        assert_eq!(
            second.result,
            Err(CompletionError::Abort("cancelled".to_owned()))
        );
        assert!(rx.try_recv().is_none());
    }

    #[test]
    fn owner_thread_guard_refuses_to_block_on_a_full_queue() {
        let (_pending, sender, rx) = create_channel();
        assert!(sender.is_owner_thread(), "created on this thread");

        for id in 1..=(COMPLETION_CHANNEL_CAPACITY as u32) {
            sender
                .try_fulfill(id, CompletionValue::Int(id as i32))
                .expect("fits");
        }

        // The blocking entry points return immediately with OwnerThread
        // instead of hanging on the queue that only this thread can drain.
        let error = sender
            .fulfill(0, CompletionValue::Undefined)
            .expect_err("owner thread must not block");
        assert_eq!(error, CompletionSendError::OwnerThread);
        assert!(error.is_owner_thread());
        assert!(!error.is_full());
        assert!(!error.is_closed());

        assert_eq!(
            sender.reject(0, CompletionError::message("full")),
            Err(CompletionSendError::OwnerThread)
        );
        assert_eq!(sender.queued_count(), COMPLETION_CHANNEL_CAPACITY);

        // Draining one slot makes room again, and the owner-thread path
        // succeeds without blocking.
        assert!(rx.try_recv().is_some());
        assert_eq!(sender.fulfill(0, CompletionValue::Undefined), Ok(()));
        assert_eq!(sender.queued_count(), COMPLETION_CHANNEL_CAPACITY);
    }

    #[test]
    fn worker_threads_block_for_backpressure_while_owner_never_does() {
        let (_pending, sender, rx) = create_channel();
        for id in 1..=(COMPLETION_CHANNEL_CAPACITY as u32) {
            sender
                .try_fulfill(id, CompletionValue::Int(id as i32))
                .expect("fits");
        }

        let worker_sender = sender.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            assert!(!worker_sender.is_owner_thread());
            worker_sender
                .fulfill(424_242, CompletionValue::String("late".to_owned()))
                .expect("worker send succeeds once space exists");
            done_tx.send(()).expect("signal done");
        });

        // The worker is blocked on the full queue: it must not finish yet.
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err(),
            "worker send must apply backpressure instead of dropping the message"
        );

        // Free one slot on the owning thread; the blocked send completes.
        let first = rx.try_recv().expect("drain one slot");
        assert_eq!(first.promise_id, 1);
        done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("worker unblocks after a slot frees");
        worker.join().expect("worker thread");

        // The late message is queued at the tail with its payload intact.
        let mut last = None;
        while let Some(completion) = rx.try_recv() {
            last = Some(completion);
        }
        let last = last.expect("worker message present");
        assert_eq!(last.promise_id, 424_242);
        assert_eq!(last.result, Ok(CompletionValue::String("late".to_owned())));
    }

    #[test]
    fn owner_thread_flag_is_false_on_other_threads_and_try_send_still_works() {
        let (_pending, sender, _rx) = create_channel();
        let worker_sender = sender.clone();
        std::thread::spawn(move || {
            assert!(!worker_sender.is_owner_thread());
            assert_eq!(
                worker_sender.try_fulfill(1, CompletionValue::Bool(true)),
                Ok(())
            );
        })
        .join()
        .expect("worker thread");
        assert_eq!(sender.queued_count(), 1);
    }

    #[test]
    fn blocked_send_timestamps_after_backpressure_wait() {
        let (_pending, sender, rx) = create_channel();
        for id in 1..=(COMPLETION_CHANNEL_CAPACITY as u32) {
            sender
                .try_fulfill(id, CompletionValue::Int(id as i32))
                .expect("fits");
        }
        let worker_sender = sender.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            worker_sender
                .fulfill(777, CompletionValue::Undefined)
                .expect("send succeeds once a slot frees");
            done_tx.send(()).expect("signal done");
        });

        // Let the worker block on the full queue, then free one slot.
        std::thread::sleep(std::time::Duration::from_millis(30));
        let unblocked_at = Instant::now();
        assert!(rx.try_recv().is_some());
        done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("worker unblocks");
        worker.join().expect("worker thread");

        let mut late = None;
        while let Some(completion) = rx.try_recv() {
            if completion.promise_id == 777 {
                late = Some(completion);
            }
        }
        let late = late.expect("worker message present");
        assert!(
            late.queued_at.expect("enqueue timestamp") >= unblocked_at,
            "queued_at must be stamped after the backpressure wait, not before it"
        );
    }
}
