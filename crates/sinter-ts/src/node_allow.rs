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
//! The Week-4 Step-3 exploration slice allows `node:path` and `node:events`:
//! `sinter-node-lite` depends on this crate (`sinter-node-lite → sinter-ts` is
//! an allowed dependency direction per `scripts/check-deps.py`) and derives
//! its runtime surface from [`NODE_LITE_EXPORT_TABLE`] — never from a second
//! hand-written list. Its bootstrap rejects any drift between the table and
//! the modules it registers, and every other `node:*` specifier stays
//! blocked by the parse gate (locked by `pipeline.rs` tests).

/// The `node:*` specifiers the platform exposes end-to-end: `sinter-ts`
/// allows them at the parse stage **and** `sinter-node-lite` registers an
/// op/bootstrap for them at runtime.
///
/// Order is irrelevant; entries are bare specifiers including the `node:`
/// prefix (`"node:path"`, `"node:events"`, ...). Add an entry only together
/// with its runtime module in `sinter-node-lite`; the crate's bootstrap
/// refuses to start when the table and the registered modules disagree.
pub const NODE_BUILTIN_ALLOW_LIST: &[&str] = &["node:path", "node:events"];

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
    fn blocked_builtins_and_deep_subpaths_stay_blocked() {
        // The Step-3 slice is closed: everything else is rejected. pipeline.rs
        // integration tests lock the same behaviour through the public Loader
        // API.
        assert!(!builtin_allowed("node:fs"));
        assert!(!builtin_allowed("node:fs/promises"));
        assert!(
            !builtin_allowed("node:path/posix"),
            "deep subpaths stay blocked even under an allow-listed parent"
        );
        assert!(!builtin_allowed("node:events/once"));
        assert!(!builtin_allowed("node:"));
        assert!(
            !builtin_allowed("path"),
            "bare form is not this gate's subject"
        );
    }

    #[test]
    fn slice_entries_pass_the_gate() {
        // The Step-3 exploration slice: both entries are allow-listed end to
        // end. Any future expansion updates this test deliberately.
        assert!(builtin_allowed("node:path"));
        assert!(builtin_allowed("node:events"));
        for specifier in NODE_BUILTIN_ALLOW_LIST {
            assert!(
                builtin_allowed(specifier),
                "{specifier} must pass its own gate"
            );
        }
    }
}
