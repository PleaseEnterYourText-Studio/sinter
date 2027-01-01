//! `sinter-node-lite` — opt-in Node compatibility slice for Sinter.
//!
//! This is the Week-4 Step-3 exploration slice: instead of shimming Node into
//! `sinter-web`, a separate crate ships a small, explicit subset of `node:*`
//! builtins and the runtime registry that serves them. The dependency
//! direction is `sinter-node-lite → sinter-ts` + `sinter-core`
//! (`scripts/check-deps.py` allows it); `sinter-core` stays free of Node
//! semantics and keeps its `!Send` owner-thread contract.
//!
//! # How the allow list stays the single source of truth
//!
//! [`sinter_ts::NODE_LITE_EXPORT_TABLE`] is the only place specifiers are
//! listed: `sinter-ts` gates `node:*` imports with it (`builtin_allowed`), and
//! this crate derives its runtime surface from the same constant:
//!
//! 1. `sinter-ts` lets an allow-listed `node:*` import through the parse gate
//!    and records it on the importer's [`sinter_ts::ModuleNode`] as a builtin
//!    dependency (no file resolution, no graph node);
//! 2. [`NodeLiteExtension`] registers one sync op, `op_node_builtin_specifiers`,
//!    which returns the export table as JSON;
//! 3. the bootstrap JS parses that manifest and accepts module registrations
//!    only for listed specifiers (`registry_bootstrap.js`), then verifies in
//!    `registry_finalize.js` that every listed specifier registered. Either
//!    mismatch makes [`sinter_core::RuntimeCore::register_extension`] fail
//!    with a clear message instead of producing a graph whose import the
//!    runtime cannot serve.
//!
//! # Runtime seam
//!
//! Module *execution* is Week-5 work, so the slice exposes the registry
//! through a non-enumerable host global:
//!
//! * `globalThis.nodeLite.importModule(specifier)` returns the builtin's
//!   frozen ES-module-style namespace object (sorted own keys, null
//!   prototype, `@@toStringTag` `'Module'`) — the object an
//!   `import * as ns from '<specifier>'` will receive once the executor wires
//!   imports. Specifiers outside the export table throw
//!   `ERR_UNSUPPORTED_MODULE` (the design's whitelist-stop error);
//! * `globalThis.nodeLite.specifiers()` returns a copy of the allow list.
//!
//! # Modules in this slice
//!
//! * `node:path` — the POSIX implementation (`path.posix === path` as in Node
//!   on POSIX): `resolve`, `normalize`, `isAbsolute`, `join`, `relative`,
//!   `toNamespacedPath`, `dirname`, `basename`, `extname`, `format`, `parse`,
//!   `sep`, `delimiter`. Validation errors mirror Node 22's
//!   `ERR_INVALID_ARG_TYPE` / `ERR_OUT_OF_RANGE` names, codes and messages.
//! * `node:events` — `EventEmitter` (`on`/`addListener`, `once`,
//!   `prependListener`, `prependOnceListener`, `off`/`removeListener`,
//!   `removeAllListeners`, `emit`, `listeners`, `rawListeners`,
//!   `listenerCount`, `eventNames`, `setMaxListeners`/`getMaxListeners`,
//!   `newListener`/`removeListener` notifications, unhandled-`'error'`
//!   throwing, `defaultMaxListeners` and the `EventEmitter`/`listenerCount`/
//!   `getMaxListeners`/`setMaxListeners` statics) plus the `once(emitter,
//!   name[, options])` promise helper (honours `options.signal` for any
//!   `AbortSignal`-shaped object, e.g. `sinter-web`'s `AbortSignal`).
//!
//! Both modules were differential-tested against Node 22.22.2 while being
//! written (32k+ path checks and randomized EventEmitter traces); the Rust
//! integration tests in `tests/node_lite.rs` pin curated vectors from that
//! comparison so CI stays hermetic (no Node required).
//!
//! # Known boundaries (documented, not bugs)
//!
//! * Only `node:path` and `node:events` are allow-listed; every other
//!   `node:*` specifier (and deep subpaths such as `node:path/posix`) is
//!   rejected by `sinter-ts` with `LoaderError::BuiltinBlocked`, and
//!   `nodeLite.importModule` throws `ERR_UNSUPPORTED_MODULE`.
//! * `node:path` is POSIX-only: no `win32`, no `matchesGlob`, no legacy
//!   `_makeLong`. `resolve`/`relative` anchor relative inputs at the virtual
//!   working directory `'/'` because `process.cwd()` does not exist yet;
//!   there is no `process.chdir`.
//! * `node:events`: `captureRejections` is accepted and ignored (async
//!   listener rejections are not captured), no `MaxListenersExceededWarning`
//!   (the runtime has no `process.emitWarning`), no `EventTarget` interop,
//!   and no `EventEmitterAsyncResource` / `addAbortListener` /
//!   `getEventListeners` / `errorMonitor` / `events.on` async iterator.
//!   `ERR_UNHANDLED_ERROR` formats primitives like Node; plain-object values
//!   use a best-effort representation instead of `util.inspect`.
//! * `events.once` rejects aborts with a plain `Error` named `AbortError`
//!   (`code = 'ABORT_ERR'`, `cause = signal.reason`) — the runtime has no
//!   `DOMException` class, so Node's legacy DOMException `code` (20) is not
//!   reproduced.
//! * Errors thrown by both modules are plain engine built-ins with a `code`
//!   property; there are no Node error classes (`ERR_*` constructors).
//! * The host seam is the `globalThis.nodeLite` global, not a real `import`
//!   of `node:*`; wiring it into module execution is Week-5 work.

#![warn(missing_docs)]

use sinter_core::{Extension, OpDescriptor, OpError, OpInvocation, OpResult, OpState};
use sinter_ts::NODE_LITE_EXPORT_TABLE;

/// Name of the sync op that returns [`NODE_LITE_EXPORT_TABLE`] as a JSON
/// array string for the bootstrap JS.
pub const OP_NODE_BUILTIN_SPECIFIERS: &str = "op_node_builtin_specifiers";

/// Returns the allow-listed `node:*` specifiers as a JSON array string.
///
/// The bootstrap JS parses the manifest to bound module registration and to
/// verify completeness (see the crate docs). Returning JSON keeps the bridge
/// on the existing string-value path of [`OpInvocation::string_value`].
fn op_node_builtin_specifiers(
    _: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let manifest = serde_json::to_string(NODE_LITE_EXPORT_TABLE)
        .map_err(|_| OpError::internal("failed to serialize NODE_LITE_EXPORT_TABLE"))?;
    Ok(OpResult::Sync(invocation.string_value(&manifest)))
}

/// Combined bootstrap script. Order matters: the registry must exist before
/// the module bootstraps register into it, and the finalizer must run after
/// every registration so a missing module fails runtime creation.
const BOOTSTRAP: &str = concat!(
    include_str!("registry_bootstrap.js"),
    include_str!("path_bootstrap.js"),
    include_str!("events_bootstrap.js"),
    include_str!("registry_finalize.js"),
);

/// Opt-in Node compatibility extension: the allow-listed builtin modules
/// (`node:path`, `node:events`) behind the runtime module registry.
#[derive(Debug, Default)]
pub struct NodeLiteExtension;

impl Extension for NodeLiteExtension {
    fn name(&self) -> &'static str {
        "sinter-node-lite"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![OpDescriptor::sync(
            OP_NODE_BUILTIN_SPECIFIERS,
            op_node_builtin_specifiers,
        )]
    }

    fn bootstrap_js(&self) -> &'static str {
        BOOTSTRAP
    }
}
