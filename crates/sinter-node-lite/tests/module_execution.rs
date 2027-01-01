//! End-to-end module execution tests: `sinter-ts::Loader` graph → `sinter-core`
//! ESM executor, with allow-listed `node:*` builtins served by
//! `sinter-node-lite` through `SyntheticModule`s (`nodeLite.importModule`).

use std::fs;
use std::path::Path;

use sinter_core::{BuiltinModules, HostModule, HostModuleGraph, RuntimeCore, SinterError};
use sinter_node_lite::NodeLiteExtension;
use sinter_ts::{Loader, TsOptions};

fn write(dir: &Path, name: &str, content: &str) {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fixture dir");
    }
    fs::write(path, content).expect("write fixture");
}

/// Maps a compiled `sinter-ts` graph into a host graph for `RuntimeCore`.
fn to_host_graph(graph: &sinter_ts::ModuleGraph) -> HostModuleGraph {
    HostModuleGraph {
        entry: graph.entry,
        modules: graph
            .nodes
            .iter()
            .map(|node| HostModule {
                filename: node.path.to_string_lossy().into_owned(),
                code: node.module.code.clone(),
                dependencies: node.module.dependencies.clone(),
                edges: node.edges.clone(),
                builtin_dependencies: node.builtin_dependencies.clone(),
            })
            .collect(),
    }
}

fn load(dir: &Path, entry: &str, cache_dir: Option<&Path>) -> sinter_ts::ModuleGraph {
    let mut loader = Loader::new(dir, TsOptions::new(), cache_dir.map(Path::to_path_buf));
    loader.load(Path::new(entry)).expect("load graph")
}

fn node_lite_runtime() -> RuntimeCore {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(NodeLiteExtension)
        .expect("register node-lite");
    core
}

fn eval_string(core: &mut RuntimeCore, source: &str) -> String {
    let value = core.eval_script("check.js", source).expect("eval");
    core.value_to_string(value).expect("string")
}

#[test]
fn builtin_imports_resolve_through_synthetic_modules() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        dir.path(),
        "src/main.ts",
        r#"
        import path, { join as joinPath, sep } from 'node:path';
        import * as eventsNs from 'node:events';
        import { EventEmitter } from 'node:events';
        import 'node:events';

        const emitter = new EventEmitter();
        let got = 0;
        emitter.on('tick', (n: number) => {
            got = n;
        });
        emitter.emit('tick', 7);
        (globalThis as any).__nodeSummary = [
            typeof path.join,
            sep,
            joinPath('/a', 'b', '..', 'c'),
            typeof eventsNs.EventEmitter,
            typeof eventsNs.default,
            typeof eventsNs.once,
            got,
            eventsNs.EventEmitter === EventEmitter,
        ].join('|');
        export const ok = true;
        "#,
    );
    let graph = load(dir.path(), "src/main.ts", None);
    let host = to_host_graph(&graph);
    assert_eq!(host.modules.len(), 1, "builtins are not file nodes");

    let mut core = node_lite_runtime();
    core.eval_module_graph(&host, BuiltinModules::JsFunction("nodeLite.importModule"))
        .expect("module graph with node:* builtins evaluates");
    assert_eq!(
        eval_string(&mut core, "globalThis.__nodeSummary"),
        "function|/|/a/c|function|function|function|7|true"
    );
    assert_eq!(core.pending_promise_count(), 0);
}

#[test]
fn builtin_import_without_node_lite_extension_reports_load_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        dir.path(),
        "src/main.ts",
        "import path from 'node:path';\nexport const p = path.sep;\n",
    );
    let graph = load(dir.path(), "src/main.ts", None);
    let host = to_host_graph(&graph);

    let mut core = RuntimeCore::new().expect("runtime without node-lite");
    let error = core
        .eval_module_graph(&host, BuiltinModules::JsFunction("nodeLite.importModule"))
        .expect_err("missing nodeLite registry must fail");
    match error {
        SinterError::Module {
            filename,
            phase,
            message,
            ..
        } => {
            assert_eq!(phase, "load");
            assert_eq!(filename, "<builtins>");
            assert!(message.contains("nodeLite"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    // Runtime remains usable.
    assert_eq!(eval_string(&mut core, "'still-alive'"), "still-alive");
}

#[test]
fn multi_file_ts_graph_shares_instances_across_extensions_and_specifiers() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        dir.path(),
        "src/main.ts",
        r#"
        import { join } from './lib/format';
        import { tag, count } from './shared';
        import { tag as tagWithExtension } from './shared.ts';
        (globalThis as any).__tsSummary = [
            join('a', 'b'),
            tag,
            tagWithExtension,
            count(),
            (globalThis as any).__sharedRuns,
            (globalThis as any).__helperRuns,
        ].join('|');
        export const ok = true;
        "#,
    );
    write(
        dir.path(),
        "src/lib/format.ts",
        r#"
        import { tag } from '../shared';
        (globalThis as any).__helperRuns = ((globalThis as any).__helperRuns || 0) + 1;
        export const join = (a: string, b: string): string => `${tag}:${a}/${b}`;
        "#,
    );
    write(
        dir.path(),
        "src/shared.ts",
        r#"
        (globalThis as any).__sharedRuns = ((globalThis as any).__sharedRuns || 0) + 1;
        export const tag = 'T';
        export function count(): number { return 3; }
        "#,
    );

    let graph = load(dir.path(), "src/main.ts", None);
    let host = to_host_graph(&graph);
    // main + format + shared; './shared' and './shared.ts' share one node.
    assert_eq!(host.modules.len(), 3);

    let mut core = node_lite_runtime();
    core.eval_module_graph(&host, BuiltinModules::JsFunction("nodeLite.importModule"))
        .expect("multi-file TS graph evaluates");
    assert_eq!(
        eval_string(&mut core, "globalThis.__tsSummary"),
        "T:a/b|T|T|3|1|1",
        "diamond + extension alias evaluate each shared module once"
    );
    assert_eq!(core.pending_promise_count(), 0);
}

#[test]
fn tsx_classic_output_runs_with_a_fixture_supplied_react_binding() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(
        dir.path(),
        "src/app.tsx",
        r#"
        const React = {
          createElement: (tag: string, props: any, ...children: any[]) => {
            const classAttr = props && props.className ? ` class="${props.className}"` : '';
            return `<${tag}${classAttr}>${children.join('')}</${tag}>`;
          },
        };
        export const view = <div className="x">hi</div>;
        (globalThis as any).__view = view;
        "#,
    );
    let graph = load(dir.path(), "src/app.tsx", None);
    let code = &graph.nodes[graph.entry].module.code;
    assert!(
        code.contains("React.createElement"),
        "classic runtime output: {code}"
    );
    assert!(
        !code.contains("import React") && !code.contains("from \"react\""),
        "no automatic React import is emitted: {code}"
    );

    let host = to_host_graph(&graph);
    let mut core = node_lite_runtime();
    core.eval_module_graph(&host, BuiltinModules::JsFunction("nodeLite.importModule"))
        .expect("tsx fixture with its own React binding evaluates");
    assert_eq!(
        eval_string(&mut core, "globalThis.__view"),
        "<div class=\"x\">hi</div>"
    );
}

#[test]
fn disk_cache_reload_preserves_execution_semantics() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache_root = tempfile::tempdir().expect("cache dir");
    let cache = cache_root.path().join("cache");
    write(
        dir.path(),
        "src/main.ts",
        r#"
        import { join } from './lib';
        (globalThis as any).__cacheSummary = join('x', 'y') + ':' +
          ((globalThis as any).__libRuns || 0);
        export const ok = true;
        "#,
    );
    write(
        dir.path(),
        "src/lib.ts",
        "(globalThis as any).__libRuns = ((globalThis as any).__libRuns || 0) + 1;\n\
         export const join = (a: string, b: string) => `${a}-${b}`;\n",
    );

    let first = load(dir.path(), "src/main.ts", Some(&cache));
    assert!(
        first.nodes.iter().all(|node| !node.from_cache),
        "cold load compiles"
    );
    {
        // Only one runtime may be attached per thread at a time.
        let mut core_a = node_lite_runtime();
        core_a
            .eval_module_graph(
                &to_host_graph(&first),
                BuiltinModules::JsFunction("nodeLite.importModule"),
            )
            .expect("first evaluation");
        assert_eq!(
            eval_string(&mut core_a, "globalThis.__cacheSummary"),
            "x-y:1"
        );
    }

    // A fresh Loader (memory cache empty) reads the disk tier.
    let second = load(dir.path(), "src/main.ts", Some(&cache));
    assert!(
        second.nodes.iter().all(|node| node.from_cache),
        "warm load comes from the disk cache"
    );
    let mut core_b = node_lite_runtime();
    core_b
        .eval_module_graph(
            &to_host_graph(&second),
            BuiltinModules::JsFunction("nodeLite.importModule"),
        )
        .expect("cached evaluation");
    assert_eq!(
        eval_string(&mut core_b, "globalThis.__cacheSummary"),
        "x-y:1",
        "cache hit does not change execution semantics"
    );
}
