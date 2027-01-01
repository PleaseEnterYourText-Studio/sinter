//! `sinter-ts` — the TypeScript/ESM transpile-and-load pipeline of Sinter.
//!
//! This crate turns `.ts`/`.tsx` sources into plain JavaScript that the pinned
//! LibJS engine can evaluate, and builds the module graph feeding
//! `RuntimeCore::eval_script` in a later week. It is a pure host-side
//! pipeline: no engine types, no GC handles, no `sinter-libjs` dependency.
//!
//! # Pipeline
//!
//! ```text
//! Loader::load(entry)
//!   ├─ resolve (oxc_resolver): specifier → canonical file path
//!   │    single canonical key per file, so ./a and ./a.ts share one cache slot
//!   ├─ content-hash cache: key = (canonical_path, sha256(source), compiler fingerprint)
//!   │    memory + optional disk tier; a hit skips parse *and* transform
//!   ├─ parse (oxc_parser) → semantic (oxc_semantic, syntax-error check)
//!   ├─ intercept (parse stage): node:* builtins, dynamic require/import,
//!   │    native .node addons and dependency cycles are rejected with the
//!   │    full module chain before anything reaches the runtime
//!   ├─ transform (oxc_transformer): TypeScript type erasure only
//!   │    (JSX lowered with the classic runtime for .tsx; no ES downleveling —
//!   │    LibJS is modern), optional source map hook (oxc_codegen)
//!   └─ graph: nodes hold the compiled module plus resolved edges
//! ```
//!
//! # Week-3 scope notes
//!
//! * Dependency cycles are a controlled `LoaderError::Cycle` carrying the
//!   module chain. The node is inserted as a placeholder *before* its
//!   dependencies compile, so re-entry is detected, never recursed into.
//! * `require("./x")` with a string literal is normalized into a graph edge;
//!   executing CJS-style modules is Week-5 work (module execution).
//! * Bare Node builtins without the `node:` prefix surface as resolution
//!   errors. `node:*` is gated by the shared allow list (`node_allow` module):
//!   the Week-4 Step-3 exploration slice allows `node:path` and `node:events`;
//!   allow-listed specifiers pass the gate, are recorded as builtin
//!   dependencies on the importing [`ModuleNode`] (no file resolution, no
//!   graph node) and are served by `sinter-node-lite` at runtime. Every other
//!   `node:*` specifier — and every deep subpath such as `node:path/posix` —
//!   is still rejected with [`LoaderError::BuiltinBlocked`]. The same constant
//!   is the single source of truth for `sinter-node-lite`'s export table; see
//!   `node_allow` for the invariant.

#![warn(missing_docs)]

mod cache;
mod compile;
mod error;
mod graph;
mod hash;
mod node_allow;
mod options;

pub use error::{LoaderError, ModuleChain};
pub use graph::{CompiledModule, Loader, ModuleGraph, ModuleNode};
pub use node_allow::{NODE_BUILTIN_ALLOW_LIST, NODE_LITE_EXPORT_TABLE, builtin_allowed};
pub use options::{PIPELINE_VERSION, TsOptions};
