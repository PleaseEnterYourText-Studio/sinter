//! JIT configuration for the embedded engine.
//!
//! # What the engine actually offers
//!
//! LibJS decides whether its optimizing JIT runs when a `Vm` is created, from
//! the process environment variable `LIBJS_JIT` (see the upstream
//! `jit_options` module: `on` / `off` plus tuning switches). There is no
//! per-VM or runtime `jit_enabled` setter in the embedding API, and the JIT can
//! additionally be compiled out with the `jit` Cargo feature of the pinned
//! engine crate.
//!
//! Sinter therefore treats the JIT mode as a **process-wide, set-once** knob:
//!
//! * [`JitMode::from_env`] reads `LIBJS_JIT` (`off` or `off,...` disables it);
//! * [`configure_process`] writes `LIBJS_JIT` before the first VM exists, which
//!   is what `sinter --jit=off` uses so that JIT-on and JIT-off runs can be
//!   compared with the same binary;
//! * after the first [`crate::LibJsVm`] has been created the mode is frozen for
//!   the lifetime of the process. Changing it later is a programming error,
//!   reported instead of silently ignored.
//!
//! This is the week-1 spike result recorded in `docs/spikes.md` and differs from
//! the design's `jit_enabled: bool` field: the equivalent behaviour is achieved
//! without a patch to upstream.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

/// Whether the optimizing JIT should run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JitMode {
    /// Compile hot functions (`LIBJS_JIT=on`, the engine default).
    Enabled,
    /// Pure interpreter mode (`LIBJS_JIT=off`): no compilation, no feedback.
    Disabled,
}

impl JitMode {
    /// Variable the engine reads when `Vm::create` runs.
    pub const ENV: &'static str = "LIBJS_JIT";

    /// Parses the engine's environment variable. Anything that is not
    /// explicitly `off` keeps the engine default (JIT on), matching upstream:
    /// the variable accepts a comma separated option list whose first token may
    /// be `on` or `off`.
    #[must_use]
    pub fn from_env_value(value: &str) -> Self {
        let disabled = value
            .split(',')
            .map(str::trim)
            .any(|option| option.eq_ignore_ascii_case("off"));
        if disabled {
            Self::Disabled
        } else {
            Self::Enabled
        }
    }

    /// Reads `LIBJS_JIT` from the current process environment.
    #[must_use]
    pub fn from_env() -> Self {
        match std::env::var(Self::ENV) {
            Ok(value) => Self::from_env_value(&value),
            Err(_) => Self::Enabled,
        }
    }

    /// String written to `LIBJS_JIT` for this mode.
    #[must_use]
    pub const fn as_env_value(self) -> &'static str {
        match self {
            Self::Enabled => "on",
            Self::Disabled => "off",
        }
    }

    /// Stable lowercase label used in logs and benchmark reports.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Enabled => "jit-on",
            Self::Disabled => "jit-off",
        }
    }
}

impl std::fmt::Display for JitMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Error returned by [`configure_process`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JitError {
    /// A VM already exists, so the engine has read `LIBJS_JIT` already.
    #[error("the JIT mode is frozen once a VM exists (requested {requested}, active {active})")]
    Frozen {
        /// Mode requested by the caller.
        requested: JitMode,
        /// Mode the process is already running with.
        active: JitMode,
    },
}

static VM_CREATED: AtomicBool = AtomicBool::new(false);
static FROZEN_MODE: OnceLock<JitMode> = OnceLock::new();
static CONFIGURE_LOCK: Mutex<()> = Mutex::new(());

/// Sets the process-wide JIT mode. Must be called before the first VM is
/// created; calling it again with the same mode is a no-op.
///
/// # Errors
///
/// Returns [`JitError::Frozen`] when a VM already exists and the requested mode
/// differs from the active one.
pub fn configure_process(mode: JitMode) -> Result<(), JitError> {
    let _guard = CONFIGURE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(&active) = FROZEN_MODE.get() {
        return if active == mode {
            Ok(())
        } else {
            Err(JitError::Frozen {
                requested: mode,
                active,
            })
        };
    }
    if VM_CREATED.load(Ordering::Acquire) {
        let active = JitMode::from_env();
        return if active == mode {
            Ok(())
        } else {
            Err(JitError::Frozen {
                requested: mode,
                active,
            })
        };
    }
    // SAFETY: `CONFIGURE_LOCK` serialises every write to `LIBJS_JIT` and the
    // atomic above guarantees no VM (hence no concurrent `std::env::var`) has
    // been created yet. This is the documented set-once contract of this
    // module; no other code in Sinter calls `set_var`.
    unsafe { std::env::set_var(JitMode::ENV, mode.as_env_value()) };
    let _ = FROZEN_MODE.set(mode);
    Ok(())
}

/// Mode a newly created VM will use.
#[must_use]
pub fn active_mode() -> JitMode {
    if let Some(&mode) = FROZEN_MODE.get() {
        mode
    } else {
        JitMode::from_env()
    }
}

/// Records that a VM has been created, freezing the process-wide mode.
pub(crate) fn mark_vm_created() {
    VM_CREATED.store(true, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_engine_option_lists() {
        assert_eq!(JitMode::from_env_value("off"), JitMode::Disabled);
        assert_eq!(JitMode::from_env_value("off,no-hints"), JitMode::Disabled);
        assert_eq!(JitMode::from_env_value(" on "), JitMode::Enabled);
        assert_eq!(JitMode::from_env_value("threshold=10"), JitMode::Enabled);
        assert_eq!(JitMode::from_env_value(""), JitMode::Enabled);
    }
}
