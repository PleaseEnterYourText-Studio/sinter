//! Extension contract: a self-contained unit of host functionality.
//!
//! Extensions are registered in a fixed order on a [`crate::RuntimeCore`]:
//!
//! 1. every [`Extension::ops`] descriptor is added to the op registry and
//!    exposed to JavaScript under `Deno.core.ops.<name>`;
//! 2. [`Extension::on_init`] runs with exclusive access to [`OpState`] so the
//!    extension can seed resources or extension state;
//! 3. [`Extension::bootstrap_js`], if non-empty, is evaluated as a classic
//!    script to install the extension's user-facing JavaScript API.
//!
//! Extensions never receive the VM or raw GC handles. Keeping the trait free of
//! engine types is what allows `sinter-web`, `sinter-node-lite` and
//! `sinter-ts` to depend on `sinter-core` without pulling in `sinter-libjs`
//! details, and it keeps `Extension: Send + Sync` so the same value can be
//! constructed on any thread before it is handed to the owning runtime thread.

use crate::ops::OpDescriptor;
use crate::state::OpState;

/// A unit of host functionality registered on a runtime core.
pub trait Extension: Send + Sync {
    /// Stable, unique name used in diagnostics and bootstrap filenames.
    fn name(&self) -> &'static str;

    /// Ops this extension exposes to JavaScript.
    ///
    /// Names must be unique across all extensions of one runtime.
    fn ops(&self) -> Vec<OpDescriptor> {
        Vec::new()
    }

    /// JavaScript evaluated after the ops are installed.
    ///
    /// It should only define the extension's public globals (typically thin
    /// wrappers over `Deno.core.ops.*`) and must not rely on anything being
    /// loaded after it.
    fn bootstrap_js(&self) -> &'static str {
        ""
    }

    /// Called once, before `bootstrap_js`, with exclusive access to the
    /// resource table.
    ///
    /// The default implementation does nothing.
    fn on_init(&self, state: &mut OpState) {
        let _ = state;
    }
}
