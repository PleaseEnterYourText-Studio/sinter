//! Extension contract: a self-contained unit of host functionality.
//!
//! Extensions are registered in a fixed order on a [`crate::RuntimeCore`]:
//!
//! 1. every [`Extension::ops`] descriptor is added to the op registry and,
//!    for the duration of the bootstrap script only, exposed to JavaScript
//!    under `Deno.core.ops.<name>`; the namespace is frozen and removed again
//!    when registration finishes (success or failure), so user code never
//!    sees `Deno`;
//! 2. [`Extension::on_init`] runs with exclusive access to [`OpState`] so the
//!    extension can seed resources or extension state;
//! 3. [`Extension::bootstrap_js`], if non-empty, is evaluated as a classic
//!    script to install the extension's user-facing JavaScript API.
//!
//! Because the `Deno` namespace only exists while the bootstrap script runs,
//! a bootstrap must capture its ops at the top level (`const ops =
//! Deno.core.ops;`) inside closures, never look `Deno` up later. Only the ops
//! declared by the extension being registered are bound into that temporary
//! namespace, so a bootstrap cannot access ops from earlier extensions.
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
    /// wrappers over `Deno.core.ops.*` captured in a top-level `const ops =
    /// Deno.core.ops;`) and must not rely on anything being loaded after it.
    /// The `Deno` global is removed once bootstrap returns, so callbacks must
    /// close over `ops` instead of reading `Deno` when they run.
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
