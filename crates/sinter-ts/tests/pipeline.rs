//! End-to-end tests for the transpile-and-load pipeline.
//!
//! Fixtures live in a `tempfile` directory per test; every test exercises the
//! `Loader` public API the way a host would.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use sinter_ts::{Loader, LoaderError, TsOptions};

#[cfg(unix)]
fn make_cache_dir() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("cache tempdir");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod cache dir");
    dir
}

#[cfg(not(unix))]
fn make_cache_dir() -> tempfile::TempDir {
    tempfile::tempdir().expect("cache tempdir")
}

fn write(dir: &Path, name: &str, content: &str) {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fixture dir");
    }
    fs::write(path, content).expect("write fixture");
}

fn load_ok(
    root: &Path,
    entry: &str,
    options: TsOptions,
    cache_dir: Option<&Path>,
) -> (
    sinter_ts::ModuleGraph,
    Vec<std::sync::Arc<sinter_ts::CompiledModule>>,
) {
    let cache_dir = cache_dir.map(Path::to_path_buf);
    let mut loader = Loader::new(root, options, cache_dir);
    let graph = loader.load(Path::new(entry)).expect("load succeeds");
    let modules = graph.nodes.iter().map(|n| Arc::clone(&n.module)).collect();
    (graph, modules)
}

#[test]
fn erases_types_and_collects_edges() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        dir.path(),
        "src/main.ts",
        r#"
        import { greet } from './lib';
        import type { Config } from './types';
        export * from './reexport';
        const times: number = 2;
        console.log(greet(times), (undefined as Config | undefined) === undefined);
        "#,
    );
    write(
        dir.path(),
        "src/lib.ts",
        "export const greet = (n: number) => `hi ${n}`;\n",
    );
    write(dir.path(), "src/reexport.ts", "export const tag = 'r';\n");
    // NOTE: types.ts is intentionally absent — a type-only import must not
    // become a graph edge, so the file is never even resolved.

    let (graph, modules) = load_ok(dir.path(), "src/main.ts", TsOptions::new(), None);

    assert_eq!(
        graph.nodes.len(),
        3,
        "main + lib + reexport; no phantom edge"
    );
    let main = &modules[graph.entry];
    assert!(main.canonical_path.ends_with("src/main.ts"));
    // Extensionless './lib' resolved into the real file.
    assert_eq!(main.dependencies, ["./lib", "./reexport"]);
    assert_eq!(graph.nodes[0].edges, [1, 2]);
    // Type annotations erased, imports kept.
    assert!(
        !main.code.contains("number"),
        "type annotation must be erased"
    );
    assert!(main.code.contains("greet"), "value imports survive");
    // No `import type` remnant.
    assert!(!main.code.contains("import type"));
    // Output stays modern JS (no ES downleveling): template literal intact
    // in the dependency module.
    let main_node = &graph.nodes[graph.entry];
    let lib = &graph.nodes[main_node.edges[0]];
    assert!(lib.module.code.contains("hi "));
}

#[test]
fn two_specifiers_for_one_file_share_one_node() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        dir.path(),
        "src/main.ts",
        "import './lib'; import './lib.ts';\n",
    );
    write(dir.path(), "src/lib.ts", "export const x = 1;\n");

    let (graph, _) = load_ok(dir.path(), "src/main.ts", TsOptions::new(), None);
    assert_eq!(graph.nodes.len(), 2, "./lib and ./lib.ts are the same file");
    let main = &graph.nodes[graph.entry];
    assert_eq!(main.edges, [1, 1], "both edges point at the same node");
    assert_eq!(
        main.dependency_paths.len(),
        2,
        "both resolutions are recorded"
    );
    assert_eq!(main.dependency_paths[0], main.dependency_paths[1]);
}

#[test]
fn cache_hits_skip_compile_across_loads_and_loaders() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache_dir = make_cache_dir();
    write(dir.path(), "src/main.ts", "import './lib';\n");
    write(dir.path(), "src/lib.ts", "export const a = 1;\n");

    // First load compiles everything.
    let (graph, _) = load_ok(
        dir.path(),
        "src/main.ts",
        TsOptions::new(),
        Some(cache_dir.path()),
    );
    assert!(
        graph.nodes.iter().all(|n| !n.from_cache),
        "cold run compiles"
    );

    // A brand-new loader with the same cache dir hits the disk tier.
    let (graph, _) = load_ok(
        dir.path(),
        "src/main.ts",
        TsOptions::new(),
        Some(cache_dir.path()),
    );
    assert!(
        graph.nodes.iter().all(|n| n.from_cache),
        "second loader hits the disk cache"
    );

    // Changing one file invalidates only that file's entry.
    write(dir.path(), "src/lib.ts", "export const a = 2;\n");
    let (graph, _) = load_ok(
        dir.path(),
        "src/main.ts",
        TsOptions::new(),
        Some(cache_dir.path()),
    );
    let main = &graph.nodes[graph.entry];
    let lib = &graph.nodes[main.edges[0]];
    assert!(main.from_cache, "unchanged entry stays cached");
    assert!(!lib.from_cache, "changed file recompiles");
    assert!(lib.module.code.contains("2"));
}

#[test]
fn node_builtin_is_blocked_with_module_chain() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        dir.path(),
        "src/main.ts",
        "import { read } from './child';\n",
    );
    write(dir.path(), "src/child.ts", "import fs from 'node:fs';\n");

    let mut loader = Loader::new(dir.path(), TsOptions::new(), None);
    let error = loader
        .load(Path::new("src/main.ts"))
        .expect_err("node:fs must be blocked");
    match error {
        LoaderError::BuiltinBlocked { specifier, chain } => {
            assert_eq!(specifier, "node:fs");
            let rendered = chain.to_display_string();
            assert!(
                rendered.contains("main.ts") && rendered.contains("child.ts"),
                "chain names the whole path, got: {rendered}"
            );
        }
        other => panic!("expected BuiltinBlocked, got {other:?}"),
    }
}

#[test]
fn dynamic_require_and_import_are_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        dir.path(),
        "src/dyn.ts",
        "const name = 'x'; require(name); import(name);\n",
    );

    let mut loader = Loader::new(dir.path(), TsOptions::new(), None);
    let error = loader.load(Path::new("src/dyn.ts")).expect_err("dynamic");
    assert!(matches!(error, LoaderError::DynamicSpecifier { .. }));
}

#[test]
fn native_addon_is_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        dir.path(),
        "src/main.ts",
        "const addon = require('./native.node');\n",
    );

    let mut loader = Loader::new(dir.path(), TsOptions::new(), None);
    let error = loader.load(Path::new("src/main.ts")).expect_err("addon");
    match error {
        LoaderError::NativeAddon { specifier, .. } => {
            assert!(specifier.ends_with(".node"));
        }
        other => panic!("expected NativeAddon, got {other:?}"),
    }
}

#[test]
fn dependency_cycles_are_a_controlled_error_with_the_loop() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        dir.path(),
        "src/a.ts",
        "import './b';\nexport const a = 1;\n",
    );
    write(
        dir.path(),
        "src/b.ts",
        "import './a';\nexport const b = 2;\n",
    );

    let mut loader = Loader::new(dir.path(), TsOptions::new(), None);
    let error = loader.load(Path::new("src/a.ts")).expect_err("cycle");
    match error {
        LoaderError::Cycle { chain } => {
            let rendered = chain.to_display_string();
            assert!(
                rendered.contains("a.ts") && rendered.contains("b.ts"),
                "cycle names both files, got: {rendered}"
            );
        }
        other => panic!("expected Cycle, got {other:?}"),
    }
}

#[test]
fn unresolvable_specifier_names_importer() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(dir.path(), "src/main.ts", "import './missing';\n");

    let mut loader = Loader::new(dir.path(), TsOptions::new(), None);
    let error = loader.load(Path::new("src/main.ts")).expect_err("missing");
    match error {
        LoaderError::Resolve {
            specifier,
            importer,
            ..
        } => {
            assert_eq!(specifier, "./missing");
            assert!(
                importer.ends_with("main.ts"),
                "importer is named: {importer}"
            );
        }
        other => panic!("expected Resolve, got {other:?}"),
    }
}

#[test]
fn parse_errors_are_reported_per_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(dir.path(), "src/broken.ts", "let = ;\n");

    let mut loader = Loader::new(dir.path(), TsOptions::new(), None);
    let error = loader.load(Path::new("src/broken.ts")).expect_err("parse");
    assert!(matches!(error, LoaderError::Parse { .. }));
}

#[test]
fn literal_require_is_normalized_into_a_graph_edge() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        dir.path(),
        "src/main.ts",
        "const dep = require('./cjsdep');\n",
    );
    write(dir.path(), "src/cjsdep.ts", "export const value = 7;\n");

    let (graph, _) = load_ok(dir.path(), "src/main.ts", TsOptions::new(), None);
    let main = &graph.nodes[graph.entry];
    assert_eq!(main.module.dependencies, ["./cjsdep"]);
    assert_eq!(main.edges, [1]);
}

#[test]
fn source_maps_are_emitted_when_requested() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(dir.path(), "src/main.ts", "export const n: number = 1;\n");

    let (_, modules) = load_ok(
        dir.path(),
        "src/main.ts",
        TsOptions::new().with_source_maps(true),
        None,
    );
    let map = modules[0]
        .source_map
        .as_ref()
        .expect("source map requested");
    assert!(map.contains("\"sources\""), "map is JSON with sources");
    assert!(map.contains("main.ts"));

    // And absent when not requested.
    let (_, modules) = load_ok(dir.path(), "src/main.ts", TsOptions::new(), None);
    assert!(modules[0].source_map.is_none());
}

#[test]
fn tsx_is_lowered_with_the_classic_jsx_runtime() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        dir.path(),
        "src/app.tsx",
        "export const view = <div className=\"x\">hi</div>;\n",
    );

    let (_, modules) = load_ok(dir.path(), "src/app.tsx", TsOptions::new(), None);
    let code = &modules[0].code;
    assert!(
        code.contains("React.createElement"),
        "classic runtime: {code}"
    );
    assert!(!code.contains("<div"), "JSX syntax is gone");
}

#[test]
fn allow_listed_builtins_become_builtin_dependencies_not_nodes() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        dir.path(),
        "src/main.ts",
        "import path from 'node:path';\nimport './lib';\nimport { EventEmitter } from 'node:events';\nexport const p = path.join('a', 'b');\nexport { EventEmitter };\n",
    );
    write(dir.path(), "src/lib.ts", "export const x = 1;\n");

    let (graph, _) = load_ok(dir.path(), "src/main.ts", TsOptions::new(), None);
    assert_eq!(graph.nodes.len(), 2, "builtins are not file nodes");
    let main = &graph.nodes[graph.entry];
    assert_eq!(
        main.module.dependencies,
        ["node:path", "./lib", "node:events"]
    );
    assert_eq!(main.builtin_dependencies, ["node:path", "node:events"]);
    assert_eq!(main.edges, [1], "only ./lib has a file node");
    assert_eq!(main.dependency_paths.len(), 1);
    assert!(main.dependency_paths[0].ends_with("src/lib.ts"));
}

#[test]
fn literal_require_of_an_allowed_builtin_is_a_builtin_dependency() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        dir.path(),
        "src/main.ts",
        "const path = require('node:path');\nexport const p = path.join('a', 'b');\n",
    );

    let (graph, _) = load_ok(dir.path(), "src/main.ts", TsOptions::new(), None);
    assert_eq!(graph.nodes.len(), 1);
    let main = &graph.nodes[graph.entry];
    assert_eq!(main.module.dependencies, ["node:path"]);
    assert_eq!(main.builtin_dependencies, ["node:path"]);
    assert!(main.edges.is_empty());
}

#[test]
fn deep_subpaths_of_allowed_builtins_stay_blocked() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        dir.path(),
        "src/main.ts",
        "import posix from 'node:path/posix';\nexport { posix };\n",
    );

    let mut loader = Loader::new(dir.path(), TsOptions::new(), None);
    let error = loader
        .load(Path::new("src/main.ts"))
        .expect_err("deep subpaths are never allowed");
    match error {
        LoaderError::BuiltinBlocked { specifier, chain } => {
            assert_eq!(specifier, "node:path/posix");
            assert!(chain.to_display_string().contains("main.ts"));
        }
        other => panic!("expected BuiltinBlocked, got {other:?}"),
    }
}

#[test]
fn bare_builtin_name_is_not_rewritten_to_the_node_prefix() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        dir.path(),
        "src/main.ts",
        "import path from 'path';\nexport { path };\n",
    );

    let mut loader = Loader::new(dir.path(), TsOptions::new(), None);
    let error = loader
        .load(Path::new("src/main.ts"))
        .expect_err("bare 'path' is not a node: specifier");
    match error {
        LoaderError::Resolve {
            specifier,
            importer,
            ..
        } => {
            assert_eq!(specifier, "path");
            assert!(
                importer.ends_with("main.ts"),
                "importer is named: {importer}"
            );
        }
        other => panic!("expected Resolve, got {other:?}"),
    }
}

#[test]
fn memory_cache_is_shared_within_one_loader() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(dir.path(), "src/main.ts", "import './lib';\n");
    write(dir.path(), "src/lib.ts", "export const a = 1;\n");

    let mut loader = Loader::new(dir.path(), TsOptions::new(), None);
    let first = loader.load(Path::new("src/main.ts")).expect("first");
    assert!(first.nodes.iter().all(|n| !n.from_cache));
    // Same loader instance, second load: memory tier.
    let second = loader.load(Path::new("src/main.ts")).expect("second");
    assert!(second.nodes.iter().all(|n| n.from_cache));
}

#[test]
fn tampered_disk_cache_entry_is_recompiled_not_executed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache_dir = make_cache_dir();
    write(dir.path(), "main.ts", "export const value: number = 7;\n");

    let (_graph, modules) = load_ok(
        dir.path(),
        "main.ts",
        TsOptions::new(),
        Some(cache_dir.path()),
    );
    let original_code = modules[0].code.clone();

    let mut files = Vec::new();
    for entry in fs::read_dir(cache_dir.path()).expect("read cache dir") {
        let path = entry.expect("dir entry").path();
        if path.extension().is_some_and(|ext| ext == "json") {
            files.push(path);
        }
    }
    assert!(!files.is_empty(), "cold load must populate the cache");
    for path in &files {
        let mut value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(path).expect("read cache entry"))
                .expect("cache entry is JSON");
        // Attacker/corruption keeps `source_hash` intact but rewrites `code`.
        value["code"] = serde_json::json!("throw new Error('POISONED_CACHE_CODE_EXECUTED');");
        fs::write(path, value.to_string()).expect("write tampered entry");
    }

    let (graph, modules) = load_ok(
        dir.path(),
        "main.ts",
        TsOptions::new(),
        Some(cache_dir.path()),
    );
    assert!(
        !graph.nodes[graph.entry].from_cache,
        "a tampered disk entry must be rejected and recompiled"
    );
    assert_eq!(
        modules[0].code, original_code,
        "recompiled output must not contain the poisoned payload"
    );
}

#[cfg(unix)]
#[test]
fn group_or_world_writable_cache_directory_is_rejected() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let cache_dir = make_cache_dir();
    write(dir.path(), "main.ts", "export const value = 1;\n");
    fs::set_permissions(cache_dir.path(), fs::Permissions::from_mode(0o777))
        .expect("chmod cache dir");

    let mut loader = Loader::new(
        dir.path(),
        TsOptions::new(),
        Some(cache_dir.path().to_path_buf()),
    );
    let error = loader
        .load(Path::new("main.ts"))
        .expect_err("world-writable cache dir must be rejected");
    assert!(
        matches!(error, LoaderError::InsecureCache { .. }),
        "unexpected error: {error:?}"
    );
}

#[cfg(unix)]
#[test]
fn symlink_cache_directory_is_rejected() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().expect("tempdir");
    let target = tempfile::tempdir().expect("cache target");
    write(dir.path(), "main.ts", "export const value = 1;\n");
    let link = dir.path().join("cache-link");
    symlink(target.path(), &link).expect("create symlink");

    let mut loader = Loader::new(dir.path(), TsOptions::new(), Some(link));
    let error = loader
        .load(Path::new("main.ts"))
        .expect_err("symlink cache dir must be rejected");
    assert!(
        matches!(error, LoaderError::InsecureCache { .. }),
        "unexpected error: {error:?}"
    );
}

#[cfg(unix)]
#[test]
fn missing_cache_directory_is_created_with_mode_700() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    write(dir.path(), "main.ts", "export const value = 1;\n");
    let cache_dir = dir.path().join("nested").join("cache");
    load_ok(dir.path(), "main.ts", TsOptions::new(), Some(&cache_dir));
    let mode = fs::metadata(&cache_dir)
        .expect("cache dir exists")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o700, "auto-created cache dir must be private");
}
