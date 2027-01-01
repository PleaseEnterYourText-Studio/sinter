//! Errors and the module chain used in every module-graph failure.
//!
//! Every interception/resolve error carries a [`ModuleChain`] — the path
//! `entry -> ... -> failing module` — so a bad import graph is reported at
//! compile time with full context instead of a bare specifier.

use std::fmt;
use std::path::PathBuf;

/// Ordered chain of modules from the entry point to where a failure occurred.
///
/// Displayed as `a.ts -> b.ts -> c.ts` (names are relative to the loader root
/// when possible, absolute otherwise).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModuleChain(Vec<String>);

impl ModuleChain {
    /// Creates a chain whose only entry is the root module name.
    pub fn new(root: impl Into<String>) -> Self {
        Self(vec![root.into()])
    }

    /// Appends one module name.
    pub fn push(&mut self, name: impl Into<String>) {
        self.0.push(name.into());
    }

    /// Removes and returns the last module name.
    pub fn pop(&mut self) -> Option<String> {
        self.0.pop()
    }

    /// Number of modules in the chain (at least one once created with
    /// [`ModuleChain::new`]).
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the chain has no entries.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Iterates over the module names in chain order.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }

    /// Renders the chain as `a -> b -> c`.
    pub fn to_display_string(&self) -> String {
        self.0.join(" -> ")
    }
}

impl fmt::Display for ModuleChain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_display_string())
    }
}

/// Failure of one step of the transpile-and-load pipeline.
///
/// Parse/transform errors name the file and carry all engine diagnostics;
/// graph errors (blocked builtin, dynamic specifier, native addon, cycle,
/// resolution) carry the [`ModuleChain`].
#[derive(Debug, thiserror::Error)]
pub enum LoaderError {
    /// Reading the source file failed.
    #[error("io error on `{path}`: {source}")]
    Io {
        /// File that could not be read or written.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// A `node:*` builtin (or other engine-provided builtin) was imported
    /// but is not in the shared allow list
    /// ([`NODE_BUILTIN_ALLOW_LIST`](crate::NODE_BUILTIN_ALLOW_LIST); the
    /// Week-4 Step-3 slice lists `node:path` and `node:events`).
    #[error(
        "builtin module `{specifier}` is not allow-listed\n  module chain: {chain}\n  help: `node:*` builtins are gated by sinter-ts::node_allow; entries are added once sinter-node-lite registers their runtime ops"
    )]
    BuiltinBlocked {
        /// The rejected specifier.
        specifier: String,
        /// Import chain that reached it.
        chain: ModuleChain,
    },
    /// `require(expr)` / `import(expr)` with a non-literal argument.
    /// The graph must be statically analyzable, so this is rejected outright.
    #[error(
        "dynamic `require(expr)`/`import(expr)` with a non-literal argument is rejected\n  module chain: {chain}"
    )]
    DynamicSpecifier {
        /// Import chain containing the call site.
        chain: ModuleChain,
    },
    /// A native `.node` addon (resolved file or literal specifier).
    #[error(
        "native addon `{specifier}` is rejected\n  module chain: {chain}\n  help: native addons are on the design's blacklist; see docs/architecture.md"
    )]
    NativeAddon {
        /// The rejected specifier or resolved path.
        specifier: String,
        /// Import chain that reached it.
        chain: ModuleChain,
    },
    /// A dependency cycle. Reported with the full chain so the offending
    /// files are directly editable.
    #[error("circular dependency detected\n  cycle: {chain}")]
    Cycle {
        /// The chain that loops back on itself.
        chain: ModuleChain,
    },
    /// A specifier could not be resolved from its importer.
    #[error("cannot resolve `{specifier}` imported from `{importer}`: {message}")]
    Resolve {
        /// The unresolvable specifier.
        specifier: String,
        /// File containing the import.
        importer: String,
        /// Resolver message.
        message: String,
    },
    /// JavaScript/TypeScript syntax error (or semantic syntax check failure).
    #[error("parse error in `{path}`:\n{message}")]
    Parse {
        /// File that failed to parse.
        path: PathBuf,
        /// Joined engine diagnostics.
        message: String,
    },
    /// The transformer reported an error while erasing types.
    #[error("transform error in `{path}`:\n{message}")]
    Transform {
        /// File that failed to transform.
        path: PathBuf,
        /// Joined engine diagnostics.
        message: String,
    },
    /// The file extension is not a supported JS/TS source kind.
    #[error("unsupported source kind for `{path}`: {extension}")]
    UnsupportedSource {
        /// File path.
        path: PathBuf,
        /// The offending extension (with dot).
        extension: String,
    },
    /// Writing or serializing a cache entry failed.
    #[error("cache write failed for `{path}`: {message}")]
    CacheWrite {
        /// Cache entry path.
        path: PathBuf,
        /// Why the write failed.
        message: String,
    },
    /// The configured disk-cache directory failed the safety checks (not a
    /// private directory, a symbolic link, or not a directory at all).
    #[error("unsafe cache directory `{path}`: {message}")]
    InsecureCache {
        /// Offending cache directory.
        path: PathBuf,
        /// Why it was rejected.
        message: String,
    },
}

/// Formats engine diagnostics as one multi-line message.
pub(crate) fn join_diagnostics(diagnostics: oxc_diagnostics::Diagnostics) -> String {
    let lines: Vec<String> = diagnostics
        .into_vec()
        .into_iter()
        .map(|diagnostic| format!("{diagnostic}"))
        .collect();
    lines.join("\n")
}
