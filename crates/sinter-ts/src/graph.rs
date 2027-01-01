//! Module graph construction: policy interception, resolution and DFS.
//!
//! [`Loader::load`] builds a [`ModuleGraph`] from an entry file:
//!
//! 1. **Interception before resolution.** Disallowed `node:*` builtins,
//!    `.node` native addons and dynamic `require(expr)`/`import(expr)` are
//!    rejected with the module chain — a bad graph never reaches compile, let
//!    alone the runtime. Allow-listed `node:*` specifiers (`node_allow`) have
//!    no file to resolve: they are recorded as builtin dependencies of the
//!    importing node and served by `sinter-node-lite` at runtime.
//! 2. **One canonical identity per file.** Every specifier resolves through
//!    `oxc_resolver` (extension completion, exports/conditions, node_modules)
//!    and is canonicalized, so `./a` and `./a.ts` are the same node.
//! 3. **Placeholder before dependencies.** A node is inserted into the graph
//!    *before* its dependencies are visited, and an in-progress set detects
//!    re-entry as a controlled [`LoaderError::Cycle`] with the full chain.
//!    Recursion can therefore never loop forever; when module *execution*
//!    arrives (Week 5) the placeholder slot is where partial initialization
//!    backfills into.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use oxc_resolver::{ResolveOptions, Resolver};

pub use crate::cache::CompiledModule;
use crate::cache::{Cache, cache_key};
use crate::compile::{self, CompileFailure};
use crate::error::{LoaderError, ModuleChain};
use crate::hash::sha256_hex;
use crate::node_allow;
use crate::options::TsOptions;

/// File extensions accepted as JS/TS sources (`.json` and `.d.ts` excluded:
/// the pipeline compiles code, not data or type declarations).
const SOURCE_EXTENSIONS: [&str; 8] = [".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"];

/// Loads and compiles a module graph from an entry file.
pub struct Loader {
    root: PathBuf,
    options: TsOptions,
    resolver: Resolver,
    cache: Cache,
}

/// A compiled module graph: nodes in DFS discovery order, edges as indices.
///
/// Only source files become nodes; allow-listed `node:*` builtins are
/// recorded per node in [`ModuleNode::builtin_dependencies`] and resolved by
/// the runtime's builtin registry instead.
#[derive(Debug)]
pub struct ModuleGraph {
    /// Index of the entry module in [`ModuleGraph::nodes`].
    pub entry: usize,
    /// Nodes in discovery order; `nodes[entry]` is the entry module.
    pub nodes: Vec<ModuleNode>,
}

/// One node of the module graph.
#[derive(Debug)]
pub struct ModuleNode {
    /// Canonical path of the source file.
    pub path: PathBuf,
    /// Compiled output (shared with the cache).
    pub module: Arc<CompiledModule>,
    /// Canonical paths of the file dependencies, in source order.
    ///
    /// Parallel to [`Self::edges`] and to the non-builtin entries of
    /// [`CompiledModule::dependencies`].
    pub dependency_paths: Vec<PathBuf>,
    /// Indices of the file dependency nodes, in source order.
    pub edges: Vec<usize>,
    /// Allow-listed `node:*` specifiers imported by this module, in source
    /// order.
    ///
    /// Builtins have no file and no graph node: `sinter-node-lite` serves
    /// them from its runtime registry. Walking
    /// [`CompiledModule::dependencies`] in order classifies each entry —
    /// allow-listed `node:*` specifiers consume the next builtin dependency,
    /// everything else the next file edge.
    pub builtin_dependencies: Vec<String>,
    /// Whether the compiled output came from the cache (memory or disk)
    /// instead of being compiled during this `load`.
    pub from_cache: bool,
}

impl Loader {
    /// Creates a loader rooted at `root` (used for relative entry paths and
    /// for shortening names in [`ModuleChain`] messages).
    ///
    /// `cache_dir` enables the disk tier: compiled modules are stored as JSON
    /// keyed by `(canonical_path, content hash, compiler fingerprint)`, so a
    /// cold start skips parse and transform. The directory must be private
    /// (not group/world writable, not a symlink); a missing directory is
    /// created with mode 0700. See `cache.rs` for the trust boundary.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>, options: TsOptions, cache_dir: Option<PathBuf>) -> Self {
        Self {
            root: root.into(),
            options,
            resolver: Resolver::new(ResolveOptions {
                // ESM-only module execution: the `require` condition is
                // deliberately absent, so a package whose `exports` lists
                // `require` before `import` still resolves to its ESM entry
                // instead of its CJS build (`exports` keys are matched in
                // object order). Resolution is not part of the compile cache
                // key, so this does not require a PIPELINE_VERSION bump.
                condition_names: vec!["node".to_owned(), "import".into(), "default".into()],
                extensions: SOURCE_EXTENSIONS.iter().map(|s| (*s).to_owned()).collect(),
                // `builtin_modules: false` keeps the resolver away from
                // builtins entirely; `node:*` is rejected earlier by policy.
                builtin_modules: false,
                ..ResolveOptions::default()
            }),
            cache: Cache::new(cache_dir),
        }
    }

    /// Compiles `entry` and its whole import graph.
    ///
    /// # Errors
    ///
    /// Fails with [`LoaderError`] for I/O, blocked builtins, native addons,
    /// dynamic specifiers, unresolvable specifiers, dependency cycles, and
    /// parse/transform errors — always with the failing module named.
    pub fn load(&mut self, entry: &Path) -> Result<ModuleGraph, LoaderError> {
        self.cache.prepare()?;
        let entry_path = self.resolve_entry(entry)?;

        let mut builder = Builder {
            loader: self,
            nodes: Vec::new(),
            index: HashMap::new(),
            in_progress: HashSet::new(),
        };
        let mut chain = ModuleChain::default();
        let entry_index = builder.visit(entry_path, &mut chain)?;
        Ok(ModuleGraph {
            entry: entry_index,
            nodes: builder.nodes,
        })
    }

    fn resolve_entry(&self, entry: &Path) -> Result<PathBuf, LoaderError> {
        // Route the entry through the resolver too, so `./main` picks up
        // `.ts` and absolute paths work unchanged. A relative entry without a
        // `./` prefix (e.g. `src/main.ts`) must not be treated as a bare
        // specifier (node_modules lookup), so it is rewritten relative.
        let directory = if entry.is_absolute() {
            entry
                .parent()
                .unwrap_or_else(|| Path::new("/"))
                .to_path_buf()
        } else {
            self.root.clone()
        };
        let raw = entry.to_string_lossy();
        let specifier = if entry.is_absolute() || raw.starts_with("./") || raw.starts_with("../") {
            raw.into_owned()
        } else {
            format!("./{raw}")
        };
        let resolved = self
            .resolver
            .resolve(&directory, &specifier)
            .map_err(|error| LoaderError::Resolve {
                specifier: specifier.clone(),
                importer: "<entry>".to_owned(),
                message: error.to_string(),
            })?;
        self.canonicalize(resolved.into_path_buf())
    }

    fn canonicalize(&self, path: PathBuf) -> Result<PathBuf, LoaderError> {
        std::fs::canonicalize(&path).map_err(|source| LoaderError::Io { path, source })
    }

    fn display_name(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned()
    }

    /// Policy check applied to every specifier before resolution.
    fn check_specifier(&self, specifier: &str, chain: &ModuleChain) -> Result<(), LoaderError> {
        if specifier.starts_with("node:") && !node_allow::builtin_allowed(specifier) {
            return Err(LoaderError::BuiltinBlocked {
                specifier: specifier.to_owned(),
                chain: chain.clone(),
            });
        }
        if specifier.ends_with(".node") {
            return Err(LoaderError::NativeAddon {
                specifier: specifier.to_owned(),
                chain: chain.clone(),
            });
        }
        Ok(())
    }

    /// Policy check applied to every resolved path (a literal `./native.node`
    /// is fully specified and passes `check_specifier`).
    fn check_resolved(&self, resolved: &Path, chain: &ModuleChain) -> Result<(), LoaderError> {
        if resolved.extension().is_some_and(|ext| ext == "node") {
            return Err(LoaderError::NativeAddon {
                specifier: resolved.to_string_lossy().into_owned(),
                chain: chain.clone(),
            });
        }
        Ok(())
    }

    fn resolve_specifier(
        &self,
        importer: &Path,
        specifier: &str,
        chain: &ModuleChain,
    ) -> Result<PathBuf, LoaderError> {
        let directory = importer.parent().unwrap_or(&self.root);
        let resolved = self
            .resolver
            .resolve(directory, specifier)
            .map_err(|error| LoaderError::Resolve {
                specifier: specifier.to_owned(),
                importer: self.display_name(importer),
                message: error.to_string(),
            })?;
        self.check_resolved(resolved.path(), chain)?;
        self.canonicalize(resolved.into_path_buf())
    }

    /// Reads + compiles (or cache-hits) one file.
    fn compile_file(
        &self,
        path: &Path,
        chain: &ModuleChain,
    ) -> Result<(CompiledModule, bool), LoaderError> {
        let source = std::fs::read_to_string(path).map_err(|source| LoaderError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let key = cache_key(path, &source, &self.options);
        if let Some(hit) = self.cache.get(&key, path, &source) {
            let module = (*hit).clone();
            return Ok((module, true));
        }

        let compiled = match compile::compile(path, &source, &self.options) {
            Ok(compiled) => compiled,
            Err(CompileFailure::Parse(message)) => {
                return Err(LoaderError::Parse {
                    path: path.to_path_buf(),
                    message,
                });
            }
            Err(CompileFailure::Transform(message)) => {
                return Err(LoaderError::Transform {
                    path: path.to_path_buf(),
                    message,
                });
            }
            Err(CompileFailure::DynamicSpecifier(_span)) => {
                return Err(LoaderError::DynamicSpecifier {
                    chain: chain.clone(),
                });
            }
            Err(CompileFailure::UnsupportedExtension(extension)) => {
                return Err(LoaderError::UnsupportedSource {
                    path: path.to_path_buf(),
                    extension,
                });
            }
        };

        let module = CompiledModule {
            canonical_path: path.to_path_buf(),
            source_hash: sha256_hex(&[source.as_bytes()]),
            code_hash: sha256_hex(&[compiled.code.as_bytes()]),
            code: compiled.code,
            source_map: compiled.source_map,
            dependencies: compiled
                .specifiers
                .into_iter()
                .map(|spec| spec.text)
                .collect(),
        };
        self.cache.store(&key, module.clone())?;
        Ok((module, false))
    }
}

/// Recursive graph builder. Nodes are inserted as placeholders before their
/// dependencies compile; re-entering an in-progress node is a cycle.
struct Builder<'a> {
    loader: &'a Loader,
    nodes: Vec<ModuleNode>,
    index: HashMap<PathBuf, usize>,
    in_progress: HashSet<PathBuf>,
}

impl Builder<'_> {
    fn visit(&mut self, path: PathBuf, chain: &mut ModuleChain) -> Result<usize, LoaderError> {
        if let Some(&index) = self.index.get(&path) {
            if self.in_progress.contains(&path) {
                // Show the loop: ... -> a.ts -> ... -> a.ts
                let mut cycle = chain.clone();
                cycle.push(self.loader.display_name(&path));
                return Err(LoaderError::Cycle { chain: cycle });
            }
            // Already compiled as a shared dependency.
            return Ok(index);
        }

        chain.push(self.loader.display_name(&path));
        let (module, from_cache) = self.loader.compile_file(&path, chain)?;

        // Placeholder first: the node exists before any dependency runs, so a
        // cyclic re-entry finds it in `in_progress` instead of recursing.
        let index = self.nodes.len();
        self.nodes.push(ModuleNode {
            path: path.clone(),
            module: Arc::new(module.clone()),
            dependency_paths: Vec::with_capacity(module.dependencies.len()),
            edges: Vec::with_capacity(module.dependencies.len()),
            builtin_dependencies: Vec::new(),
            from_cache,
        });
        self.index.insert(path.clone(), index);
        self.in_progress.insert(path.clone());

        for specifier in &module.dependencies {
            self.loader.check_specifier(specifier, chain)?;
            if node_allow::builtin_allowed(specifier) {
                // Allow-listed builtin: served by the runtime registry
                // (`sinter-node-lite`), so there is no file to resolve and no
                // child node to compile.
                self.nodes[index]
                    .builtin_dependencies
                    .push(specifier.clone());
                continue;
            }
            let resolved = self.loader.resolve_specifier(&path, specifier, chain)?;
            let child = self.visit(resolved.clone(), chain)?;
            self.nodes[index].edges.push(child);
            self.nodes[index].dependency_paths.push(resolved);
        }

        self.in_progress.remove(&path);
        chain.pop();
        Ok(index)
    }
}
