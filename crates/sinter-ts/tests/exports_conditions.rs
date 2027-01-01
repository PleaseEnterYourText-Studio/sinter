//! Conditional `exports` resolution for `node_modules` packages.
//!
//! Module execution is ESM-only, so `Loader` must resolve a package's
//! `exports` map to its ESM entry even when the package lists a `require`
//! condition before `import` (in an `exports` object the keys are matched in
//! declaration order, and the resolver's active condition set decides which
//! key wins). Locked against the real Hono 5.0.8 shape (fetched from the npm
//! registry 2027-01-01: top-level "." exports `types` + `default` pointing at
//! `./dist/index.js`) and against a dual-build package with `require` first.

use std::fs;
use std::path::{Path, PathBuf};

use sinter_ts::{Loader, TsOptions};

fn write(dir: &Path, name: &str, content: &str) {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fixture dir");
    }
    fs::write(path, content).expect("write fixture");
}

fn resolved_hono_entry(pkg_json: &str) -> PathBuf {
    let dir = tempfile::tempdir().expect("tempdir");
    write(dir.path(), "node_modules/hono/package.json", pkg_json);
    // ESM entry (the target we want) and CJS entry (the target to avoid).
    write(
        dir.path(),
        "node_modules/hono/dist/index.js",
        "export const Hono = class Hono {};\n",
    );
    write(
        dir.path(),
        "node_modules/hono/dist/cjs/index.js",
        "module.exports = { Hono: class Hono {} };\n",
    );
    write(
        dir.path(),
        "src/main.ts",
        "import { Hono } from 'hono';\nexport const app = new Hono();\n",
    );
    let mut loader = Loader::new(dir.path(), TsOptions::new(), None);
    let graph = loader.load(Path::new("src/main.ts")).expect("load");
    let main = &graph.nodes[graph.entry];
    assert_eq!(main.module.dependencies, ["hono"]);
    assert_eq!(graph.nodes.len(), 2, "hono becomes one file node");
    main.dependency_paths[0].clone()
}

fn is_esm_entry(path: &Path) -> bool {
    path.ends_with("node_modules/hono/dist/index.js")
}

#[test]
fn real_hono_5_0_8_exports_resolve_to_the_esm_entry() {
    // Exact shape of hono@5.0.8 package.json `exports["."]` (registry.npmjs.org,
    // 2027-01-01): a `types` condition followed by `default` (ESM browser/node
    // build, `type: module`).
    let pkg = r#"{
        "name": "hono",
        "version": "5.0.8",
        "type": "module",
        "main": "dist/index.js",
        "module": "dist/index.js",
        "exports": {
            ".": {
                "types": "./dist/index.d.ts",
                "default": "./dist/index.js"
            },
            "./ws": {
                "types": "./dist/helper/websocket/index.d.ts",
                "default": "./dist/helper/websocket/index.js"
            }
        }
    }"#;
    let entry = resolved_hono_entry(pkg);
    assert!(
        is_esm_entry(&entry),
        "hono must resolve to dist/index.js, got {}",
        entry.display()
    );
}

#[test]
fn require_before_import_still_resolves_to_the_esm_entry() {
    // Dual-build package listing `require` before `import`: without the
    // `require` condition in the resolver's set, the `import` branch wins.
    let nested = r#"{
        "name": "hono",
        "version": "5.0.8",
        "type": "module",
        "exports": {
            ".": {
                "types": "./dist/index.d.ts",
                "require": { "types": "./dist/index.d.ts", "default": "./dist/cjs/index.js" },
                "import": { "types": "./dist/index.d.ts", "default": "./dist/index.js" }
            }
        }
    }"#;
    let fallback = r#"{
        "name": "hono",
        "version": "5.0.8",
        "type": "module",
        "exports": {
            ".": {
                "require": "./dist/cjs/index.js",
                "import": "./dist/index.js",
                "default": "./dist/cjs/index.js"
            }
        }
    }"#;
    for (label, pkg) in [("nested", nested), ("flat", fallback)] {
        let entry = resolved_hono_entry(pkg);
        assert!(
            is_esm_entry(&entry),
            "{label}: require-before-import must resolve to dist/index.js, got {}",
            entry.display()
        );
    }
}
