//! `sinter-libjs` — the only crate in Sinter that touches the LibJS engine boundary.
//!
//! Responsibilities (and nothing else):
//!
//! * re-export the pinned upstream embedding API (`tukijs/libjs-sys`) behind one
//!   facade so every other crate depends on `sinter-libjs` instead of the raw
//!   git dependency;
//! * own the `tuki_core_attach` / `Vm` / `tuki_core_detach` lifecycle with an
//!   RAII guard ([`LibJsVm`]) whose `!Send + !Sync` marker pins the VM to its
//!   creating thread at compile time;
//! * verify that the loaded native archive was built from the same engine
//!   revision and source snapshot as the Rust sources;
//! * expose the engine's JIT switch ([`jit`]).
//!
//! Everything that looks like policy (ops, resources, event loop, modules) lives
//! in `sinter-core` and above. Keeping this crate deliberately small is what
//! makes the `unsafe` review tractable.
//!
//! # Threading contract
//!
//! LibJS's GC and VM are single-threaded. A [`LibJsVm`] may only be created,
//! used and dropped on the thread that called [`attach`]. The `!Send` marker
//! turns a cross-thread handle leak into a compile error instead of memory
//! corruption.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

pub use libjs_sys_upstream as upstream;

/// Utility types the engine API expects in signatures (for example `Utf16String`).
pub use libjs_sys_upstream::ak;

/// The pinned engine embedding API (`libjs_sys::libjs_rust::api`).
pub mod api {
    pub use libjs_sys_upstream::libjs_rust::api::*;
    /// `HostLoadImportedModule` hook type: the engine's API module does not
    /// re-export the alias itself, only the payload/referrer types it uses.
    pub use libjs_sys_upstream::libjs_rust::interpreter::vm::HostLoadImportedModule;
}

/// Raw host-callback ABI (`libjs_sys::ffi`).
pub mod ffi {
    pub use libjs_sys_upstream::ffi::*;
}

pub mod jit;
pub mod vm;

pub use jit::{JitError, JitMode};
pub use vm::{AttachError, LibJsVm};

/// Ladybird revision the Rust sources were generated from.
pub const LADYBIRD_REVISION: &str = libjs_sys_upstream::LADYBIRD_REVISION;

/// Digest of the imported engine sources (`engine.lock.json` of the pinned
/// `libjs-sys` commit).
pub const ENGINE_SNAPSHOT: &str = libjs_sys_upstream::ENGINE_SNAPSHOT;

/// Git commit of `tukijs/libjs-sys` pinned in `vendor/libjs/revision.lock`.
///
/// Kept here as a constant so that binaries can print exactly which engine they
/// embed without reading files at runtime.
pub const LIBJS_SYS_REV: &str = "7d709881ba8c2a2b83aa6d7b61527dce5500746b";

/// Convenience alias for the `tuki_core_attach` callback table.
pub use ffi::Callbacks as HostCallbacks;
