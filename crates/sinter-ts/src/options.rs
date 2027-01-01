//! Loader options and the compiler fingerprint used in cache keys.

/// Version of `sinter-ts`'s own compile pipeline, hashed into every cache
/// key alongside the oxc generation.
///
/// # Bump rules
///
/// Bump this constant whenever the pipeline can produce different output or
/// different interception decisions **for the same input and the same
/// `TsOptions`**:
///
/// * transformer/codegen changes — different oxc option choices, JSX lowering
///   behaviour, output formatting that matters downstream;
/// * interception changes — new blocked specifier classes, changed
///   `node:*`/dynamic-import/`.node` rejection rules, changed cycle
///   detection.
///
/// History: `v2` = Week-3 pipeline; `v3` = Week-4 Step-3 exploration slice —
/// allow-listed `node:*` builtins (`node:path`, `node:events`) pass the parse
/// gate and become builtin dependencies instead of being blocked.
///
/// Bumping is safe-direction-by-construction: old disk-cache entries simply
/// miss and are recompiled, never reused or corrupted. Adding oxc as a new
/// generation also lands here (see `fingerprint`).
pub const PIPELINE_VERSION: &str = "v3";

/// Options that affect how a module is compiled.
///
/// Changing any option changes the cache fingerprint, so stale compiled
/// output is never reused. The fingerprint hashes the `Debug` rendering plus
/// a pipeline marker that includes the oxc generation; bumping oxc therefore
/// invalidates the cache (safe direction: re-compile, never corrupt).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TsOptions {
    /// Produce a source map (JSON string, per module) so runtime stack traces
    /// can be mapped back to the original `.ts` lines later. Maps cost extra
    /// codegen work and cache space; off by default.
    pub source_maps: bool,
}

impl TsOptions {
    /// Default options.
    #[must_use]
    pub const fn new() -> Self {
        Self { source_maps: false }
    }

    /// Enables source-map generation for line-number mapping.
    #[must_use]
    pub const fn with_source_maps(mut self, yes: bool) -> Self {
        self.source_maps = yes;
        self
    }

    /// Stable string hashed into the cache key.
    ///
    /// Composition: pipeline version (`PIPELINE_VERSION`, covers this crate's
    /// own transform/intercept semantics) + the pinned oxc generation + the
    /// `Debug` rendering of the options. Any of the three changing
    /// invalidates old caches; see [`PIPELINE_VERSION`] for when to bump.
    pub(crate) fn fingerprint(&self) -> String {
        format!("sinter-ts/{PIPELINE_VERSION}/oxc-0.164/{self:?}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_is_stable_and_option_sensitive() {
        let plain = TsOptions::new();
        let maps = TsOptions::new().with_source_maps(true);

        // Stable across calls (same key on every load).
        assert_eq!(plain.fingerprint(), plain.fingerprint());

        // Option changes invalidate the key.
        assert_ne!(plain.fingerprint(), maps.fingerprint());

        // The pipeline version and oxc generation are part of the key, so a
        // bump of either invalidates old disk caches.
        assert!(plain.fingerprint().contains(PIPELINE_VERSION));
        assert!(plain.fingerprint().contains("oxc-0.164"));
    }
}
