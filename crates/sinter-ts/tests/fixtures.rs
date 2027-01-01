//! Fixture-backed pipeline tests.
//!
//! `fixtures/src/` holds realistic TS/TSX sources that `tsc --noEmit`
//! type-checks (run by `scripts/gate.sh` when tsc is available). These tests
//! pin the *runtime* half of the same contract: the pipeline must erase the
//! types from exactly those files and keep the runtime behaviour intact.
//! Keeping both halves on the same fixtures is what stops type-contract
//! drift from hiding behind erasure.

use std::path::Path;

use sinter_ts::{Loader, TsOptions};

fn fixtures_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures")
}

#[test]
fn app_fixture_erases_types_and_keeps_value_imports() {
    let src = fixtures_dir().join("src");
    let mut loader = Loader::new(&src, TsOptions::new(), None);
    let graph = loader.load(&src.join("app.ts")).expect("app.ts compiles");

    let app = &graph.nodes[graph.entry];
    let code = &app.module.code;

    // Type-only constructs must be gone. (The fixture's leading comments
    // mention these words, so match on code shapes, not bare words.)
    assert!(!code.contains("interface"), "interfaces erased");
    assert!(!code.contains(": string"), "annotations erased");
    assert!(
        !code.contains("satisfies Vec2"),
        "satisfies operator erased, got:\n{code}"
    );
    assert!(
        !code.contains("enum Mode"),
        "enum declaration erased (lowered instead)"
    );

    // Value imports and runtime logic must stay — including the generic
    // helper `firstTag`: erasing type parameters keeps the function body.
    assert!(code.contains("./math"), "value import kept");
    assert!(code.contains("dot"), "imported binding referenced");
    assert!(
        code.contains("function firstTag"),
        "generic function survives erasure with its body"
    );
    assert!(code.contains("describe"), "exported function kept");

    // The `type Axis` import specifier must not survive erasure.
    assert!(!code.contains("Axis"), "type-only import specifier erased");

    // Cross-module edge to math.ts exists and compiles too.
    assert_eq!(
        app.module.dependencies,
        ["./math"],
        "one import edge with the literal specifier"
    );
    let math_node = &graph.nodes[app.edges[0]];
    assert!(
        math_node.module.code.contains("export function dot"),
        "math.ts compiled"
    );
}

#[test]
fn tsx_fixture_lowers_to_classic_runtime() {
    let src = fixtures_dir().join("src");
    let mut loader = Loader::new(&src, TsOptions::new(), None);
    let graph = loader
        .load(&src.join("component.tsx"))
        .expect("component.tsx compiles");

    let code = &graph.nodes[graph.entry].module.code;
    assert!(
        code.contains("React.createElement"),
        "classic runtime factory present"
    );
    assert!(!code.contains(": JSX.Element"), "return annotation erased");
    assert!(
        !code.contains("interface JsxElement"),
        "local interface erased"
    );
    assert!(code.contains("className"), "props survive lowering");
    assert!(code.contains("Greeting"), "exported component kept");
}
