//! Host event loop: timers requested by the engine plus deferred events.
//!
//! LibJS (through LibCore's `EventLoopManager` in the pinned native archive)
//! never owns a thread. It reports timer registrations through
//! [`sinter_libjs::ffi::Callbacks`]; this module is the host side of that
//! contract:
//!
//! * `schedule(context, id, interval_nanoseconds, reload)` stores a timer for
//!   `id`; `reload == true` re-arms it after every firing until cancelled;
//! * `cancel(context, id)` removes it (and makes any queued firing stale);
//! * `wake(wake_context)` only sets an atomic flag because the engine may call
//!   it from another thread;
//! * `unsupported(context, code)` records the operation code instead of
//!   aborting the process.
//!
//! The callback context is a stable `Box`-allocated [`LoopInner`] owned by the
//! [`EventLoop`], which the runtime keeps alive until after `tuki_core_detach`.
//! All timer state is single-threaded; only [`WakeFlag`] uses atomics.
//!
//! # Determinism and reentrancy
//!
//! [`TimerSet`] takes `now` as a parameter, so ordering tests need no sleeps.
//! [`EventLoop::poll`] never holds a `RefCell` borrow while it calls back into
//! the engine (`tuki_core_fire_timer`), because firing a timer may run
//! JavaScript that schedules or cancels more timers. Callbacks additionally use
//! `try_borrow_mut`, so an unexpected reentrant borrow degrades to a dropped
//! schedule rather than a panic across the C ABI.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use sinter_libjs::ffi;

/// Upper bound on timers fired in one [`EventLoop::poll`] call. JavaScript may
/// re-arm zero-delay timers from a timeout callback; the bound keeps a single
/// poll from starving the rest of the worker.
const MAX_TIMERS_PER_POLL: usize = 1024;

/// Upper bound on engine events dispatched in one poll call.
const MAX_EVENTS_PER_POLL: usize = 4096;

/// Far-future fallback when a timer delay overflows `Instant`.
const MAX_TIMER_DELAY: Duration = Duration::from_secs(60 * 60 * 24 * 365);

/// Summary of one [`EventLoop::poll`] call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PollReport {
    /// Number of timers armed by the engine that fired.
    pub timers_fired: usize,
    /// Number of deferred engine events processed.
    pub events_dispatched: usize,
    /// Whether a cross-thread wake-up was observed.
    pub woken: bool,
    /// Number of async-op promises settled with a completion message during
    /// this poll. Set by `RuntimeCore::poll_event_loop`; `EventLoop::poll`
    /// leaves it at zero.
    pub promises_settled: usize,
    /// Number of pending async-op promises rejected with an `AbortError`
    /// because their abort handle was triggered before this poll. Set by
    /// `RuntimeCore::poll_event_loop`; `EventLoop::poll` leaves it at zero.
    pub promises_aborted: usize,
}

impl PollReport {
    /// Whether nothing happened during the poll.
    #[must_use]
    pub const fn is_idle(&self) -> bool {
        self.timers_fired == 0
            && self.events_dispatched == 0
            && !self.woken
            && self.promises_settled == 0
            && self.promises_aborted == 0
    }
}

/// One scheduled timer.
#[derive(Clone, Copy, Debug)]
struct TimerEntry {
    generation: u64,
    deadline: Instant,
    interval: Duration,
    reload: bool,
}

/// A queued firing. Stale entries are skipped by comparing `generation` with
/// the live entry in `TimerSet::entries`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Queued {
    deadline: Instant,
    id: isize,
    generation: u64,
}

/// Timer table with deterministic `now`-based firing.
#[derive(Default)]
struct TimerSet {
    entries: HashMap<isize, TimerEntry>,
    queue: BinaryHeap<Reverse<Queued>>,
    next_generation: u64,
}

impl TimerSet {
    fn schedule(&mut self, id: isize, interval: Duration, reload: bool, now: Instant) {
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        let deadline = now.checked_add(interval).unwrap_or(now + MAX_TIMER_DELAY);
        self.entries.insert(
            id,
            TimerEntry {
                generation,
                deadline,
                interval,
                reload,
            },
        );
        self.queue.push(Reverse(Queued {
            deadline,
            id,
            generation,
        }));
    }

    fn cancel(&mut self, id: isize) {
        self.entries.remove(&id);
    }

    /// Removes and returns every timer due at `now`, re-arming repeating ones.
    fn take_due(&mut self, now: Instant) -> Vec<isize> {
        let mut fired = Vec::new();
        while let Some(&Reverse(queued)) = self.queue.peek() {
            if queued.deadline > now {
                break;
            }
            self.queue.pop();
            let Some(entry) = self.entries.get(&queued.id).copied() else {
                continue;
            };
            if entry.generation != queued.generation || entry.deadline != queued.deadline {
                continue;
            }
            if entry.reload {
                let generation = self.next_generation;
                self.next_generation = self.next_generation.wrapping_add(1);
                let deadline = now
                    .checked_add(entry.interval)
                    .unwrap_or(now + MAX_TIMER_DELAY);
                self.entries.insert(
                    queued.id,
                    TimerEntry {
                        generation,
                        deadline,
                        ..entry
                    },
                );
                self.queue.push(Reverse(Queued {
                    deadline,
                    id: queued.id,
                    generation,
                }));
            } else {
                self.entries.remove(&queued.id);
            }
            fired.push(queued.id);
        }
        fired
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.entries.values().map(|entry| entry.deadline).min()
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Thread-safe wake flag. `wake` may be invoked from any thread.
#[derive(Default)]
struct WakeFlag {
    pending: AtomicBool,
}

impl WakeFlag {
    fn set(&self) {
        self.pending.store(true, Ordering::Release);
    }

    fn take(&self) -> bool {
        self.pending.swap(false, Ordering::AcqRel)
    }
}

/// State addressed by the engine's callback context pointers.
///
/// Boxed by [`EventLoop`] and never moved while the VM is attached.
struct LoopInner {
    timers: RefCell<TimerSet>,
    wake: WakeFlag,
    unsupported_count: AtomicU32,
    last_unsupported: AtomicU32,
}

extern "C" fn host_schedule(
    context: *mut c_void,
    id: isize,
    interval_nanoseconds: u64,
    reload: bool,
) {
    if context.is_null() {
        return;
    }
    // SAFETY: the runtime passes the stable `LoopInner` pointer and keeps it
    // alive until after `tuki_core_detach`; the engine calls this on the owning
    // thread only.
    let inner = unsafe { &*context.cast::<LoopInner>() };
    // `try_borrow_mut` never panics; a reentrant call would otherwise abort
    // when unwinding across the C ABI.
    let Ok(mut timers) = inner.timers.try_borrow_mut() else {
        return;
    };
    timers.schedule(
        id,
        Duration::from_nanos(interval_nanoseconds),
        reload,
        Instant::now(),
    );
}

extern "C" fn host_cancel(context: *mut c_void, id: isize) {
    if context.is_null() {
        return;
    }
    // SAFETY: same contract as `host_schedule`.
    let inner = unsafe { &*context.cast::<LoopInner>() };
    if let Ok(mut timers) = inner.timers.try_borrow_mut() {
        timers.cancel(id);
    }
}

extern "C" fn host_wake(wake_context: *mut c_void) {
    if wake_context.is_null() {
        return;
    }
    // SAFETY: `wake_context` is the stable `WakeFlag` owned by the EventLoop,
    // which outlives the VM endpoint. This may run on any thread, so it only
    // touches atomics.
    let wake = unsafe { &*wake_context.cast::<WakeFlag>() };
    wake.set();
}

extern "C" fn host_unsupported(context: *mut c_void, operation: u32) {
    if context.is_null() {
        return;
    }
    // SAFETY: same contract as `host_schedule`.
    let inner = unsafe { &*context.cast::<LoopInner>() };
    inner.unsupported_count.fetch_add(1, Ordering::Relaxed);
    inner.last_unsupported.store(operation, Ordering::Relaxed);
}

/// Owns host-side event loop state and hands raw pointers to the engine.
pub struct EventLoop {
    inner: Box<LoopInner>,
}

impl EventLoop {
    /// Creates an idle event loop with no timers.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Box::new(LoopInner {
                timers: RefCell::new(TimerSet::default()),
                wake: WakeFlag::default(),
                unsupported_count: AtomicU32::new(0),
                last_unsupported: AtomicU32::new(0),
            }),
        }
    }

    /// Returns the callback table and its two context pointers for
    /// `tuki_core_attach`.
    ///
    /// The pointers stay valid until this `EventLoop` is dropped. The runtime
    /// must drop the VM (which calls `tuki_core_detach`) before this value.
    pub(crate) fn host_endpoint(&self) -> (ffi::Callbacks, *mut c_void, *mut c_void) {
        let callbacks = ffi::Callbacks {
            schedule: host_schedule,
            cancel: host_cancel,
            wake: host_wake,
            unsupported: host_unsupported,
        };
        let context = (&*self.inner as *const LoopInner)
            .cast_mut()
            .cast::<c_void>();
        let wake_context = (&self.inner.wake as *const WakeFlag)
            .cast_mut()
            .cast::<c_void>();
        (callbacks, context, wake_context)
    }

    /// Fires due timers, then dispatches deferred engine events.
    ///
    /// Must only be called on the owning thread while the VM endpoint is
    /// attached (the runtime calls it from `poll_event_loop`).
    pub fn poll(&mut self) -> PollReport {
        let mut report = PollReport::default();
        let now = Instant::now();

        // Take due timers under a short borrow, then fire them with no borrow
        // held so their JS callbacks can schedule/cancel timers.
        loop {
            let due = match self.inner.timers.try_borrow_mut() {
                Ok(mut timers) => timers.take_due(now),
                Err(_) => break,
            };
            if due.is_empty() {
                break;
            }
            for id in due {
                if report.timers_fired >= MAX_TIMERS_PER_POLL {
                    break;
                }
                report.timers_fired += 1;
                // SAFETY: the VM endpoint is attached on this thread and we
                // are between JS call frames.
                unsafe {
                    ffi::tuki_core_fire_timer(id);
                }
            }
            if report.timers_fired >= MAX_TIMERS_PER_POLL {
                break;
            }
        }

        // Drain deferred events posted through LibCore's thread event queue.
        loop {
            // SAFETY: same as `tuki_core_fire_timer`.
            let processed = unsafe { ffi::tuki_core_dispatch_events() };
            report.events_dispatched += processed;
            if processed == 0 || report.events_dispatched >= MAX_EVENTS_PER_POLL {
                break;
            }
        }

        report.woken = self.inner.wake.take();
        report
    }

    /// Number of timers currently armed.
    #[must_use]
    pub fn pending_timer_count(&self) -> usize {
        self.inner
            .timers
            .try_borrow()
            .map_or(0, |timers| timers.len())
    }

    /// Earliest deadline among armed timers, if any.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.inner
            .timers
            .try_borrow()
            .ok()
            .and_then(|timers| timers.next_deadline())
    }

    /// Number of engine operations reported through `unsupported`.
    #[must_use]
    pub fn unsupported_count(&self) -> u32 {
        self.inner.unsupported_count.load(Ordering::Relaxed)
    }

    /// Last operation code reported through `unsupported`.
    #[must_use]
    pub fn last_unsupported_code(&self) -> u32 {
        self.inner.last_unsupported.load(Ordering::Relaxed)
    }
}

impl Default for EventLoop {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: u64) -> Instant {
        Instant::now() + Duration::from_secs(seconds)
    }

    #[test]
    fn timers_fire_in_deadline_order_and_only_once() {
        let origin = at(0);
        let mut set = TimerSet::default();
        set.schedule(1, Duration::from_secs(30), false, origin);
        set.schedule(2, Duration::from_secs(10), false, origin);
        set.schedule(3, Duration::from_secs(20), false, origin);

        assert!(set.take_due(origin + Duration::from_secs(5)).is_empty());
        assert_eq!(set.take_due(origin + Duration::from_secs(10)), vec![2]);
        assert_eq!(set.take_due(origin + Duration::from_secs(35)), vec![3, 1]);
        assert!(set.take_due(origin + Duration::from_secs(60)).is_empty());
        assert_eq!(set.len(), 0);
    }

    #[test]
    fn cancelled_timers_never_fire() {
        let origin = at(0);
        let mut set = TimerSet::default();
        set.schedule(1, Duration::from_secs(5), false, origin);
        set.schedule(2, Duration::from_secs(5), false, origin);
        set.cancel(1);
        assert_eq!(set.take_due(origin + Duration::from_secs(5)), vec![2]);
        assert_eq!(set.len(), 0);
    }

    #[test]
    fn rescheduling_same_id_invalidates_old_entry() {
        let origin = at(0);
        let mut set = TimerSet::default();
        set.schedule(1, Duration::from_secs(5), false, origin);
        set.schedule(1, Duration::from_secs(50), false, origin);
        assert!(set.take_due(origin + Duration::from_secs(10)).is_empty());
        assert_eq!(set.take_due(origin + Duration::from_secs(50)), vec![1]);
        assert_eq!(set.len(), 0);
    }

    #[test]
    fn repeating_timers_rearm_until_cancelled() {
        let origin = at(0);
        let mut set = TimerSet::default();
        set.schedule(7, Duration::from_secs(10), true, origin);
        assert_eq!(set.take_due(origin + Duration::from_secs(10)), vec![7]);
        assert_eq!(set.len(), 1);
        assert_eq!(
            set.take_due(origin + Duration::from_secs(19)),
            Vec::<isize>::new()
        );
        assert_eq!(set.take_due(origin + Duration::from_secs(20)), vec![7]);
        set.cancel(7);
        assert_eq!(set.len(), 0);
        assert!(set.take_due(origin + Duration::from_secs(100)).is_empty());
    }

    #[test]
    fn zero_delay_timer_is_due_immediately() {
        let origin = at(0);
        let mut set = TimerSet::default();
        set.schedule(1, Duration::ZERO, false, origin);
        assert_eq!(set.take_due(origin), vec![1]);
    }

    #[test]
    fn host_callbacks_round_trip_through_endpoint() {
        let event_loop = EventLoop::new();
        let (callbacks, context, wake_context) = event_loop.host_endpoint();
        (callbacks.schedule)(context, 42, 1_000_000_000_000, false);
        assert_eq!(event_loop.pending_timer_count(), 1);
        assert!(event_loop.next_deadline().is_some());
        (callbacks.cancel)(context, 42);
        assert_eq!(event_loop.pending_timer_count(), 0);
        (callbacks.wake)(wake_context);
        (callbacks.unsupported)(context, 3);
        assert_eq!(event_loop.unsupported_count(), 1);
        assert_eq!(event_loop.last_unsupported_code(), 3);
        // Null contexts are tolerated and ignored.
        (callbacks.schedule)(std::ptr::null_mut(), 1, 10, false);
        (callbacks.cancel)(std::ptr::null_mut(), 1);
        (callbacks.wake)(std::ptr::null_mut());
        (callbacks.unsupported)(std::ptr::null_mut(), 1);
    }
}
