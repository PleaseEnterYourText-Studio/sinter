//! The `attach → VM → detach` lifecycle guard.
//!
//! Upstream requires a strict protocol on one thread: `tuki_core_attach` before
//! any VM exists, every `Vm` destroyed before `tuki_core_detach`, and the
//! callback context kept alive until detach returns. [`LibJsVm`] encodes that
//! protocol in a type that cannot be sent to another thread.

use std::ffi::{CStr, c_void};
use std::marker::PhantomData;
use std::thread::{self, ThreadId};

use crate::api::Vm;
use crate::ffi;
use crate::{ENGINE_SNAPSHOT, LADYBIRD_REVISION};

/// Failure while attaching the host to the native bridge or verifying the
/// loaded native archive.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AttachError {
    /// `tuki_core_attach` returned false: this thread already has an endpoint
    /// attached (or the native loop could not be created).
    #[error("tuki_core_attach rejected the endpoint (already attached on this thread?)")]
    AlreadyAttached,
    /// The loaded native archive reports a different Ladybird revision than
    /// the Rust sources were built from.
    #[error("native archive revision mismatch: archive {archive}, build {expected}")]
    RevisionMismatch {
        /// Revision reported by `libjs_native_revision()`.
        archive: String,
        /// Revision compiled into the Rust crate.
        expected: &'static str,
    },
    /// The loaded native archive reports a different engine source snapshot.
    #[error("native archive engine snapshot mismatch: archive {archive}, build {expected}")]
    SnapshotMismatch {
        /// Snapshot reported by `libjs_native_engine_snapshot()`.
        archive: String,
        /// Snapshot compiled into the Rust crate.
        expected: &'static str,
    },
}

/// Revision reported by the loaded native archive (`libjs_native_revision`).
#[must_use]
pub fn native_revision() -> &'static str {
    // SAFETY: the bridge returns a process-lifetime NUL-terminated constant.
    let raw = unsafe { CStr::from_ptr(ffi::libjs_native_revision()) };
    raw.to_str().unwrap_or("<non-utf8>")
}

/// Engine snapshot reported by the loaded native archive.
#[must_use]
pub fn native_engine_snapshot() -> &'static str {
    // SAFETY: the bridge returns a process-lifetime NUL-terminated constant.
    let raw = unsafe { CStr::from_ptr(ffi::libjs_native_engine_snapshot()) };
    raw.to_str().unwrap_or("<non-utf8>")
}

/// Fails if the linked native archive does not match the Rust engine sources.
///
/// This is the build-time guarantee of `vendor/libjs/verify.py` re-checked at
/// run time: a mismatched archive must never be able to run JS.
pub fn verify_native_matches_build() -> Result<(), AttachError> {
    let revision = native_revision();
    if revision != LADYBIRD_REVISION {
        return Err(AttachError::RevisionMismatch {
            archive: revision.to_owned(),
            expected: LADYBIRD_REVISION,
        });
    }
    let snapshot = native_engine_snapshot();
    if snapshot != ENGINE_SNAPSHOT {
        return Err(AttachError::SnapshotMismatch {
            archive: snapshot.to_owned(),
            expected: ENGINE_SNAPSHOT,
        });
    }
    Ok(())
}

/// An attached LibJS VM pinned to the thread that created it.
///
/// Dropping the value destroys the VM first and detaches the native host
/// endpoint afterwards, which is exactly the order upstream requires.
pub struct LibJsVm {
    vm: Option<Box<Vm>>,
    owner: ThreadId,
    // `*const ()` is neither `Send` nor `Sync`; the VM holds GC roots, cell
    // pointers and a thread-local execution context stack.
    _not_send_or_sync: PhantomData<*const ()>,
}

impl LibJsVm {
    /// Attaches the host endpoint and creates a VM on the current thread.
    ///
    /// `callbacks` and the two opaque pointers implement the host side of
    /// LibJS's scheduler (see `libjs_sys::ffi::Callbacks`). `context` is
    /// handed to `schedule`/`cancel`/`unsupported`, `wake_context` to `wake`;
    /// both must outlive the returned value.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that `context` stays valid until the returned
    /// `LibJsVm` is dropped (which calls `tuki_core_detach`), and that no other
    /// `LibJsVm` is attached on this thread. Every callback must be safe to
    /// call from the engine with those pointers during the lifetime of the VM.
    pub unsafe fn attach(
        callbacks: ffi::Callbacks,
        context: *mut c_void,
        wake_context: *mut c_void,
    ) -> Result<Self, AttachError> {
        verify_native_matches_build()?;
        // SAFETY: the caller upholds the pointer-lifetime and single-endpoint
        // contract documented above; the callbacks are plain C ABI functions.
        let attached = unsafe { ffi::tuki_core_attach(callbacks, context, wake_context) };
        if !attached {
            return Err(AttachError::AlreadyAttached);
        }
        crate::jit::mark_vm_created();
        // The engine has now read the process-wide JIT mode.
        let vm = Vm::create();
        Ok(Self {
            vm: Some(vm),
            owner: thread::current().id(),
            _not_send_or_sync: PhantomData,
        })
    }

    /// Borrows the underlying engine VM.
    ///
    /// # Panics
    ///
    /// Panics if called from a thread other than the owning one (a programming
    /// error that `!Send` already prevents for safe code).
    #[must_use]
    pub fn vm(&self) -> &Vm {
        self.assert_owner();
        self.vm.as_deref().expect("VM is alive until drop")
    }

    /// Thread that owns this VM.
    #[must_use]
    pub fn owner_thread(&self) -> ThreadId {
        self.owner
    }

    /// Panics when called off the owning thread.
    pub fn assert_owner(&self) {
        assert_eq!(
            thread::current().id(),
            self.owner,
            "LibJsVm used from a thread other than its owner"
        );
    }
}

impl Drop for LibJsVm {
    fn drop(&mut self) {
        // A wrong-thread drop would corrupt the engine's thread-local endpoint.
        // `assert_owner` panics; `!Send` makes this unreachable from safe code.
        self.assert_owner();
        // Destroy the VM before detaching: the engine requires it.
        drop(self.vm.take());
        // SAFETY: `attach` succeeded on this thread and no VM is alive in it.
        unsafe { ffi::tuki_core_detach() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" fn noop_schedule(_: *mut c_void, _: isize, _: u64, _: bool) {}
    extern "C" fn noop_cancel(_: *mut c_void, _: isize) {}
    extern "C" fn noop_wake(_: *mut c_void) {}
    extern "C" fn noop_unsupported(_: *mut c_void, _: u32) {}

    fn noop_callbacks() -> ffi::Callbacks {
        ffi::Callbacks {
            schedule: noop_schedule,
            cancel: noop_cancel,
            wake: noop_wake,
            unsupported: noop_unsupported,
        }
    }

    #[test]
    fn native_archive_matches_rust_sources() {
        verify_native_matches_build().expect("pinned archive must match the build");
    }

    #[test]
    fn attach_create_and_drop_on_one_thread() {
        // SAFETY: this test owns its thread and passes null contexts that the
        // no-op callbacks never dereference.
        let vm = unsafe {
            LibJsVm::attach(noop_callbacks(), std::ptr::null_mut(), std::ptr::null_mut())
        }
        .expect("attach");
        assert_eq!(vm.owner_thread(), thread::current().id());
        let _ = vm.vm();
    }

    #[test]
    fn second_attach_on_same_thread_is_rejected() {
        // SAFETY: as above.
        let first = unsafe {
            LibJsVm::attach(noop_callbacks(), std::ptr::null_mut(), std::ptr::null_mut())
        }
        .expect("first attach");
        // SAFETY: as above; the failure path does not detach someone else's endpoint.
        let second = unsafe {
            LibJsVm::attach(noop_callbacks(), std::ptr::null_mut(), std::ptr::null_mut())
        };
        assert!(matches!(second.err(), Some(AttachError::AlreadyAttached)));
        drop(first);
    }
}
