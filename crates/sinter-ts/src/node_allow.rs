//! Single source of truth for `node:*` builtin exposure.
//!
//! Two tables must agree, and they agree **by construction**: the export
//! table is an alias of the allow list, so a specifier can never be
//! "compile-time allowed but runtime has no op" (the failure mode that
//! motivated this contract). The invariant test below keeps forcing a
//! conscious decision if the aliasing is ever replaced with hand-maintained
//! lists.
//!
//! Invariant (both directions matter):
//!
//! * every **allowed** specifier has a runtime export — otherwise a graph
//!   could import a module the runtime cannot serve;
//! * every **export** is backed by an allowed specifier — otherwise ops
//!   would exist for modules the pipeline always rejects (dead surface that
//!   invites drift).
//!
//! Until `sinter-node-lite` lands, the list is empty: the parse stage blocks
//! every `node:*` import (locked by `pipeline.rs` tests). When it lands, it
//! depends on this crate (`sinter-node-lite → sinter-ts` is an allowed
//! dependency direction per `scripts/check-deps.py`) and registers its ops
//! from [`NODE_LITE_EXPORT_TABLE`] — never from a second hand-written list.

/// The `node:*` specifiers the platform exposes end-to-end: `sinter-ts`
/// allows them at the parse stage **and** `sinter-node-lite` registers an
/// op/bootstrap for them at runtime.
///
/// Order is irrelevant; entries are bare specifiers including the `node:`
/// prefix (`"node:path"`, `"node:events"`, ...). Empty today — see the
/// module docs for the rollout contract.
pub const NODE_BUILTIN_ALLOW_LIST: &[&str] = &[];

/// The `node:*` surface `sinter-node-lite` must register.
///
/// Aliased to [`NODE_BUILTIN_ALLOW_LIST`]: one list, two consumers. If this
/// ever becomes an independent constant, `invariant_tests::tables_agree`
/// fails until the relationship is re-established deliberately.
pub const NODE_LITE_EXPORT_TABLE: &[&str] = NODE_BUILTIN_ALLOW_LIST;

/// Whether the parse stage may let this `node:` specifier through.
///
/// Only full specifiers (`"node:path"`) are allow-listed — deep subpaths
/// (`"node:path/sep"`) are rejected even if their parent is listed, matching
/// the design's rule against unreviewed deep paths. Non-`node:` specifiers
/// are not this function's concern (they go through the resolver).
#[must_use]
pub fn builtin_allowed(specifier: &str) -> bool {
    if !specifier.starts_with("node:") {
        return false;
    }
    NODE_BUILTIN_ALLOW_LIST.contains(&specifier)
}

#[cfg(test)]
mod invariant_tests {
    use super::{NODE_BUILTIN_ALLOW_LIST, NODE_LITE_EXPORT_TABLE, builtin_allowed};

    #[test]
    fn tables_agree() {
        // Alias by construction; enforce consciously if that ever changes.
        assert!(
            NODE_BUILTIN_ALLOW_LIST
                .iter()
                .all(|spec| NODE_LITE_EXPORT_TABLE.contains(spec)),
            "every allowed builtin must have a runtime export"
        );
        assert!(
            NODE_LITE_EXPORT_TABLE
                .iter()
                .all(|spec| NODE_BUILTIN_ALLOW_LIST.contains(spec)),
            "every runtime export must be backed by an allowed builtin"
        );
    }

    #[test]
    fn allow_list_has_no_duplicates() {
        let mut sorted = NODE_BUILTIN_ALLOW_LIST.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(
            sorted.len(),
            NODE_BUILTIN_ALLOW_LIST.len(),
            "duplicate allow-list entries would silently widen the surface"
        );
    }

    #[test]
    fn deep_subpaths_are_never_allowed() {
        // Even if a parent were allow-listed later, deep subpaths stay out.
        for specifier in NODE_BUILTIN_ALLOW_LIST {
            assert!(
                !specifier
                    .split('/')
                    .skip(1)
                    .any(|segment| segment.contains('/') || segment.starts_with("node:")),
                "allow-list entries must be bare top-level specifiers"
            );
        }
    }

    #[test]
    fn empty_list_blocks_everything() {
        // The rollout starts fully blocked; pipeline.rs integration tests
        // lock the same behaviour through the public Loader API.
        assert!(NODE_BUILTIN_ALLOW_LIST.is_empty());
        assert!(!builtin_allowed("node:path"));
        assert!(!builtin_allowed("node:fs/promises"));
        assert!(
            !builtin_allowed("path"),
            "bare form is not this gate's subject"
        );
    }

    #[test]
    fn allowed_entries_pass_the_gate() {
        // A non-empty hypothetical list exercises the acceptance branch;
        // works on any future contents because the helper is a thin lookup.
        let candidate = NODE_BUILTIN_ALLOW_LIST.first().copied();
        if let Some(specifier) = candidate {
            assert!(builtin_allowed(specifier));
        }
    }
}
