//! Host-side resource table keyed by monotonically increasing resource ids
//! (`rid`).
//!
//! # Design notes
//!
//! * **`rid` values are never reused.** Monotonic allocation makes stale ids
//!   fail closed instead of silently aliasing a new resource (ABA). A wider
//!   `u32` counter is enough for more than four billion resources per core;
//!   exhaustion is reported by panicking in `put`, which cannot happen in any
//!   realistic process (it would require keeping every id alive).
//! * **Only Rust data lives here.** `OpState` must never store `Gc`, `Value`,
//!   `CellRoot` or other GC handles: resources are dropped by Rust, GC cells are
//!   owned by the VM and rooted on the owning thread for a short scope.
//! * **Drop is a safety net.** `Drop for OpState` drains resources explicitly
//!   before the map is destroyed; each resource's own `Drop` runs exactly once,
//!   which is what closes sockets/timers when a runtime shuts down with
//!   resources still open.

use std::any::Any;
use std::collections::HashMap;

/// Per-core resource and extension state.
///
/// See the module documentation for the ownership rules.
pub struct OpState {
    /// Next id to hand out. Starts at 1 so that `0` is never a valid rid.
    next_rid: u32,
    resources: HashMap<u32, Box<dyn Any>>,
    extensions: HashMap<&'static str, Box<dyn Any>>,
    /// Bookkeeping for an in-flight extension registration (see
    /// [`Self::begin_transaction`]); `None` outside a transaction.
    transaction_created: Option<TransactionCreated>,
}

/// Entries written while a registration transaction is active.
///
/// Only the keys are recorded, not the values: rollback removes the entries
/// from the live maps so each value is dropped exactly once.
#[derive(Default)]
struct TransactionCreated {
    resources: Vec<u32>,
    extensions: Vec<&'static str>,
}

impl OpState {
    /// Creates an empty resource table.
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_rid: 1,
            resources: HashMap::new(),
            extensions: HashMap::new(),
            transaction_created: None,
        }
    }

    /// Starts recording resources and extensions created from now on so a
    /// failed extension registration can drop them again.
    ///
    /// See [`Self::rollback_transaction`] for what rollback does and does not
    /// restore.
    pub(crate) fn begin_transaction(&mut self) {
        debug_assert!(
            self.transaction_created.is_none(),
            "registration transactions are not nested"
        );
        self.transaction_created = Some(TransactionCreated::default());
    }

    /// Keeps everything created since [`Self::begin_transaction`] and ends
    /// the transaction.
    pub(crate) fn commit_transaction(&mut self) {
        self.transaction_created = None;
    }

    /// Drops every resource and extension created since
    /// [`Self::begin_transaction`] and ends the transaction.
    ///
    /// All created entries are detached from the maps before any destructor
    /// runs, so a panicking `Drop` cannot leave the table half rolled back;
    /// remaining detached values are still dropped during unwinding (a second
    /// panicking destructor aborts, as anywhere in Rust). Resources are
    /// dropped before extensions, matching [`Drop`].
    ///
    /// Entries that existed before the transaction and were removed or
    /// replaced while it ran are not restored — ownership of those values
    /// already moved to the caller that removed them — and in-place mutations
    /// through [`Self::get_mut`] / [`Self::extension_mut`] are not undone.
    pub(crate) fn rollback_transaction(&mut self) {
        let Some(created) = self.transaction_created.take() else {
            return;
        };
        let resources: Vec<Box<dyn Any>> = created
            .resources
            .iter()
            .filter_map(|rid| self.resources.remove(rid))
            .collect();
        let extensions: Vec<Box<dyn Any>> = created
            .extensions
            .iter()
            .filter_map(|name| self.extensions.remove(name))
            .collect();
        drop(resources);
        drop(extensions);
    }

    /// Stores a Rust resource and returns its new `rid`.
    ///
    /// The returned id is unique for the lifetime of this `OpState`; it is
    /// never reused even after [`take`](Self::take) or [`remove`](Self::remove).
    ///
    /// # Panics
    ///
    /// Panics if the monotonic `u32` id space is exhausted. With one id per
    /// live or previously closed resource that requires more than
    /// `u32::MAX - 1` allocations on a single core, so this is unreachable in
    /// practice.
    pub fn put<T: 'static>(&mut self, value: T) -> u32 {
        let rid = self.next_rid;
        self.next_rid = rid
            .checked_add(1)
            .expect("OpState rid space exhausted (more than u32::MAX resources)");
        self.resources.insert(rid, Box::new(value));
        if let Some(created) = &mut self.transaction_created {
            created.resources.push(rid);
        }
        rid
    }

    /// Borrows the resource stored under `rid`, or `None` if `rid` is unknown
    /// or holds a different type.
    #[must_use]
    pub fn get<T: 'static>(&self, rid: u32) -> Option<&T> {
        self.resources.get(&rid)?.downcast_ref::<T>()
    }

    /// Mutably borrows the resource stored under `rid`.
    #[must_use]
    pub fn get_mut<T: 'static>(&mut self, rid: u32) -> Option<&mut T> {
        self.resources.get_mut(&rid)?.downcast_mut::<T>()
    }

    /// Removes the resource under `rid` and returns it, like `close(rid)`.
    ///
    /// If `rid` holds a resource of another type it is left in place and
    /// `None` is returned; the resource is never dropped by a failed downcast.
    pub fn take<T: 'static>(&mut self, rid: u32) -> Option<T> {
        let boxed = self.resources.remove(&rid)?;
        match boxed.downcast::<T>() {
            Ok(value) => Some(*value),
            Err(other) => {
                // Put it back unchanged so a wrong-typed take cannot leak or
                // destroy a live resource.
                self.resources.insert(rid, other);
                None
            }
        }
    }

    /// Removes and drops whatever resource is stored under `rid`.
    ///
    /// Returns `true` when a resource was present.
    pub fn remove(&mut self, rid: u32) -> bool {
        self.resources.remove(&rid).is_some()
    }

    /// Whether a resource is currently stored under `rid`.
    #[must_use]
    pub fn contains(&self, rid: u32) -> bool {
        self.resources.contains_key(&rid)
    }

    /// Number of live resources.
    #[must_use]
    pub fn len(&self) -> usize {
        self.resources.len()
    }

    /// Whether no resources are open.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.resources.is_empty()
    }

    /// Number of resources ever allocated (next id minus the reserved `0`).
    ///
    /// Useful for leak assertions in tests and for metrics.
    #[must_use]
    pub fn allocated_count(&self) -> u32 {
        self.next_rid - 1
    }

    /// Stores an extension-owned value under a static name, replacing and
    /// returning any previous value.
    pub fn set_extension<T: 'static>(&mut self, name: &'static str, value: T) -> Option<T> {
        let previous = self.extensions.insert(name, Box::new(value));
        if previous.is_none()
            && let Some(created) = &mut self.transaction_created
        {
            created.extensions.push(name);
        }
        previous.and_then(|boxed| boxed.downcast::<T>().ok().map(|value| *value))
    }

    /// Borrows an extension value by name.
    #[must_use]
    pub fn extension<T: 'static>(&self, name: &'static str) -> Option<&T> {
        self.extensions.get(name)?.downcast_ref::<T>()
    }

    /// Mutably borrows an extension value by name.
    #[must_use]
    pub fn extension_mut<T: 'static>(&mut self, name: &'static str) -> Option<&mut T> {
        self.extensions.get_mut(name)?.downcast_mut::<T>()
    }

    /// Removes an extension value, dropping it if present.
    pub fn remove_extension(&mut self, name: &'static str) -> bool {
        self.extensions.remove(name).is_some()
    }

    /// Drops every resource now, in unspecified order.
    ///
    /// The same happens automatically on drop; this is for host-controlled
    /// shutdown ordering.
    pub fn clear_resources(&mut self) {
        self.resources.clear();
    }
}

impl Default for OpState {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for OpState {
    fn drop(&mut self) {
        // Explicit drain documents the shutdown guarantee and destroys every
        // resource before extensions, so a resource can never observe a
        // half-destroyed extension and vice versa.
        self.resources.clear();
        self.extensions.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn put_get_take_round_trip() {
        let mut state = OpState::new();
        assert!(state.is_empty());
        let rid = state.put(String::from("hello"));
        assert_eq!(rid, 1);
        assert_eq!(state.get::<String>(rid).map(String::as_str), Some("hello"));
        assert_eq!(state.len(), 1);
        assert!(state.contains(rid));
        assert_eq!(state.take::<String>(rid).as_deref(), Some("hello"));
        assert!(state.is_empty());
        assert!(!state.contains(rid));
    }

    #[test]
    fn rids_are_never_reused() {
        let mut state = OpState::new();
        let first = state.put(1u32);
        assert!(state.remove(first));
        let second = state.put(2u32);
        assert_ne!(first, second);
        assert_eq!(first, 1);
        assert_eq!(second, 2);
        assert_eq!(state.allocated_count(), 2);
    }

    #[test]
    fn wrong_type_does_not_destroy_resource() {
        let mut state = OpState::new();
        let rid = state.put(String::from("keep me"));
        assert!(state.get::<u64>(rid).is_none());
        assert!(state.take::<u64>(rid).is_none());
        // The failed downcast must have put the box back.
        assert_eq!(
            state.get::<String>(rid).map(String::as_str),
            Some("keep me")
        );
        assert!(state.remove(rid));
        assert!(!state.remove(rid));
    }

    #[test]
    fn dropping_state_runs_resource_destructors_once() {
        struct Tracked(Rc<Cell<u32>>);
        impl Drop for Tracked {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        let drops = Rc::new(Cell::new(0));
        let mut state = OpState::new();
        let _ = state.put(Tracked(Rc::clone(&drops)));
        let rid = state.put(Tracked(Rc::clone(&drops)));
        assert!(state.take::<Tracked>(rid).is_some());
        assert_eq!(drops.get(), 1);
        drop(state);
        assert_eq!(drops.get(), 2);
    }

    #[test]
    fn extensions_are_typed_and_replacable() {
        let mut state = OpState::new();
        let _ = state.set_extension("counter", 7u32);
        assert_eq!(state.extension::<u32>("counter"), Some(&7));
        assert!(state.extension::<String>("counter").is_none());
        *state.extension_mut::<u32>("counter").unwrap() += 1;
        assert_eq!(state.extension::<u32>("counter"), Some(&8));
        let previous = state.set_extension("counter", 100u32);
        assert_eq!(previous, Some(8));
        assert!(state.remove_extension("counter"));
        assert!(!state.remove_extension("counter"));
    }

    #[test]
    fn transaction_rollback_drops_created_entries_once_and_keeps_prior_state() {
        struct Tracked(Rc<Cell<u32>>);
        impl Drop for Tracked {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        let drops = Rc::new(Cell::new(0));
        let mut state = OpState::new();
        let baseline = state.put(Tracked(Rc::clone(&drops)));
        let _ = state.set_extension("pre_existing", 1u32);

        state.begin_transaction();
        let created_rid = state.put(Tracked(Rc::clone(&drops)));
        let _ = state.set_extension("created", 2u32);
        assert_eq!(drops.get(), 0);
        state.rollback_transaction();

        // Only the resource created inside the transaction was dropped.
        assert_eq!(drops.get(), 1);
        assert!(!state.contains(created_rid));
        assert!(state.contains(baseline));
        assert!(state.extension::<u32>("created").is_none());
        assert_eq!(state.extension::<u32>("pre_existing"), Some(&1));
        // Resource ids stay monotonic across rollback: the rolled-back rid is
        // never handed out again.
        assert!(state.put(0u32) > created_rid);
    }

    #[test]
    fn transaction_rollback_leaves_replaced_and_removed_entries_as_the_caller_left_them() {
        // Rollback only removes entries created during the transaction. A
        // pre-existing entry that the transaction replaced (or removed) is
        // not restored, because `set_extension` handed ownership of the old
        // value to the caller; this test pins that documented contract.
        let mut state = OpState::new();
        let _ = state.set_extension("replaced", 1u32);
        let baseline_rid = state.put(String::from("kept"));

        state.begin_transaction();
        assert_eq!(state.set_extension("replaced", 2u32), Some(1));
        assert!(state.remove(baseline_rid));
        state.rollback_transaction();

        assert_eq!(state.extension::<u32>("replaced"), Some(&2));
        assert!(!state.contains(baseline_rid));
        assert!(state.is_empty());
    }

    #[test]
    fn transaction_rollback_clears_the_table_when_a_resource_drop_panics() {
        struct PanickingDrop;
        impl Drop for PanickingDrop {
            fn drop(&mut self) {
                panic!("resource drop boom");
            }
        }

        let mut state = OpState::new();
        let baseline = state.put(7u32);
        state.begin_transaction();
        let created = state.put(PanickingDrop);
        let _ = state.set_extension("created", 1u32);

        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            state.rollback_transaction();
        }))
        .expect_err("panicking destructor must propagate");
        let message = panic
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
            .unwrap_or_default();
        assert!(
            message.contains("resource drop boom"),
            "panic was: {message}"
        );

        // The table and transaction bookkeeping are clean despite the panic:
        // only the pre-existing resource remains and a new transaction can
        // start normally.
        assert!(!state.contains(created));
        assert!(state.contains(baseline));
        assert!(state.extension::<u32>("created").is_none());
        state.begin_transaction();
        state.commit_transaction();
    }

    #[test]
    fn transaction_commit_keeps_created_entries() {
        struct Tracked(Rc<Cell<u32>>);
        impl Drop for Tracked {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        let drops = Rc::new(Cell::new(0));
        let mut state = OpState::new();
        state.begin_transaction();
        let rid = state.put(Tracked(Rc::clone(&drops)));
        let _ = state.set_extension("committed", 7u32);
        state.commit_transaction();

        assert_eq!(drops.get(), 0);
        assert!(state.contains(rid));
        assert_eq!(state.extension::<u32>("committed"), Some(&7));
        // Rolling back after commit is a no-op.
        state.rollback_transaction();
        assert!(state.contains(rid));
        assert_eq!(drops.get(), 0);
        drop(state);
        assert_eq!(drops.get(), 1);
    }
}
