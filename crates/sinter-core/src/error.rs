//! Errors surfaced by the runtime host.
//!
//! JavaScript exceptions never cross the JS/Rust boundary as `Throw` values in
//! the public API: they are converted to [`SinterError::Exception`] (evaluation
//! boundary) or to [`crate::ops::OpError`] (op boundary), so host code never has
//! to reason about engine-owned handles.

use sinter_libjs::api::{Root, Utf16View, Value, Vm};
use sinter_libjs::{AttachError, JitError};

/// Top-level error type returned by `RuntimeCore` entry points.
#[derive(Debug, thiserror::Error)]
pub enum SinterError {
    /// The host endpoint could not be attached or the native archive does not
    /// match the Rust sources.
    #[error(transparent)]
    Attach(#[from] AttachError),

    /// The pinned `libjs` crate does not expose a runtime JIT switch and the
    /// process-wide JIT mode was already frozen differently.
    #[error(transparent)]
    Jit(#[from] JitError),

    /// Realm initialization threw while creating the global object.
    #[error("failed to initialize the JavaScript realm: {message}")]
    RealmInit {
        /// Formatted JavaScript exception value.
        message: String,
    },

    /// The supplied source could not be parsed.
    #[error("syntax error in {filename}: {message}")]
    Parse {
        /// Script or module identifier shown in diagnostics.
        filename: String,
        /// All parser errors, separated by `; `.
        message: String,
    },

    /// Evaluation threw an uncaught JavaScript exception.
    #[error("uncaught exception: {message}")]
    Exception {
        /// Formatted JavaScript exception value.
        message: String,
    },

    /// An extension or op registration was rejected before any state changed.
    #[error("op `{op}` is already registered")]
    DuplicateOp {
        /// Offending op name.
        op: &'static str,
    },

    /// An op was registered with an empty name.
    #[error("op names must not be empty")]
    EmptyOpName,

    /// Two extensions with the same [`crate::Extension::name`] were registered
    /// on one runtime.
    #[error("extension `{name}` is already registered")]
    DuplicateExtension {
        /// Offending extension name.
        name: &'static str,
    },

    /// Helpers like `with_op_state` and op dispatch borrow the resource table;
    /// calling back into them while it is already borrowed is rejected instead
    /// of panicking.
    #[error("the op state is already borrowed (reentrant op dispatch)")]
    OpStateBorrowed,

    /// A source string contained a lone surrogate or otherwise invalid UTF-16
    /// that the host refused to normalize.
    #[error("invalid UTF-16 in JavaScript string")]
    InvalidUtf16,

    /// A host module graph passed to `RuntimeCore::eval_module_graph` is
    /// malformed (empty, out-of-range indices, duplicate filenames, or
    /// dependency lists that do not match the edges and builtin entries).
    #[error("invalid module graph: {message}")]
    InvalidModuleGraph {
        /// What is wrong with the graph.
        message: String,
    },

    /// Loading, linking or evaluating a module failed.
    #[error("module '{filename}' failed to {phase}: {message}")]
    Module {
        /// Filename of the module associated with the failure.
        filename: String,
        /// Lifecycle phase: `"load"`, `"link"` or `"evaluate"`.
        phase: &'static str,
        /// Formatted JavaScript exception or diagnostic message.
        message: String,
    },

    /// Execution did not settle before the caller-supplied timeout.
    #[error("execution timed out: {message}")]
    Timeout {
        /// What timed out.
        message: String,
    },
}

impl SinterError {
    /// Builds an [`SinterError::Exception`] from an engine thrown value.
    pub(crate) fn exception(vm: &Vm, value: Value) -> Self {
        Self::Exception {
            message: format_exception(vm, value),
        }
    }

    /// Builds an [`SinterError::RealmInit`] from an engine thrown value.
    pub(crate) fn realm_init(vm: &Vm, value: Value) -> Self {
        Self::RealmInit {
            message: format_exception(vm, value),
        }
    }
}

/// Formats a JavaScript exception value as UTF-8 without ever panicking.
///
/// `ToString` on an exception object runs user code (for example
/// `Error.prototype.toString`), so it may itself throw; in that case a stable
/// placeholder is returned instead of losing the original failure.
pub(crate) fn format_exception(vm: &Vm, value: Value) -> String {
    // `value` may be the only handle to the thrown object/cell while
    // `to_utf16_string` allocates and can run user `toString`; root it for the
    // conversion so a GC cycle cannot collect it under us.
    let root = Root::new(vm, value);
    match root.value().to_utf16_string(vm) {
        Ok(utf16) => Utf16View::of_string(&utf16).to_utf8(),
        Err(_) => "<javascript exception value could not be converted to a string>".to_owned(),
    }
}
