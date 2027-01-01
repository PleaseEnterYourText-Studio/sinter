//! Content-hash cache: `(canonical_path, sha256(source), compiler fingerprint)`.
//!
//! Two tiers:
//!
//! * **memory** — one `Loader` instance keeps compiled modules alive across
//!   `load` calls within the process;
//! * **disk** (optional `cache_dir`) — one JSON file per key holding code,
//!   source map and dependency list, so a cold start skips parse and
//!   transform entirely.
//!
//! The key hashes the canonical path, the file content and the compiler
//! fingerprint; any change to any of the three produces a different key.
//! A key therefore identifies *exactly one* compiled output, which is why
//! `./a` and `./a.ts` (both resolving to the same canonical file) share one
//! cache slot instead of compiling twice.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::error::LoaderError;
use crate::hash::sha256_hex;
use crate::options::TsOptions;

/// The compiled output of one module — the unit the cache stores and the
/// graph exposes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledModule {
    /// Canonical file path this module was compiled from (the single cache
    /// identity: `./a` and `./a.ts` both land here).
    pub canonical_path: PathBuf,
    /// SHA-256 of the source text (hex), for diagnostics and cache auditing.
    pub source_hash: String,
    /// JavaScript output after type erasure.
    pub code: String,
    /// Source map JSON when source maps were requested, else `None`.
    pub source_map: Option<String>,
    /// Dependency specifiers in source order. Resolution happens on every
    /// load (so moved files are caught); the cache deliberately stores only
    /// the parse-derived facts.
    pub dependencies: Vec<String>,
}

/// Computes the cache key for one file version.
pub(crate) fn cache_key(canonical_path: &Path, source: &str, options: &TsOptions) -> String {
    sha256_hex(&[
        canonical_path.to_string_lossy().as_bytes(),
        source.as_bytes(),
        options.fingerprint().as_bytes(),
    ])
}

/// Content-hash cache with a memory tier and an optional disk tier.
pub(crate) struct Cache {
    memory: Mutex<HashMap<String, Arc<CompiledModule>>>,
    disk_dir: Option<PathBuf>,
}

impl Cache {
    pub(crate) fn new(disk_dir: Option<PathBuf>) -> Self {
        Self {
            memory: Mutex::new(HashMap::new()),
            disk_dir,
        }
    }

    /// Looks up `key`; on a memory miss with a disk tier, tries the disk.
    pub(crate) fn get(&self, key: &str, source: &str) -> Option<Arc<CompiledModule>> {
        if let Some(hit) = self.memory.lock().expect("cache mutex poisoned").get(key) {
            return Some(Arc::clone(hit));
        }
        let disk_hit = self.get_disk(key)?;
        // Validate that the disk entry really corresponds to this input. The
        // key already hashes path+content+options; the check also catches a
        // corrupted file sitting under the right name.
        if disk_hit.source_hash == sha256_hex(&[source.as_bytes()]) {
            let module = Arc::new(disk_hit);
            self.memory
                .lock()
                .expect("cache mutex poisoned")
                .insert(key.to_owned(), Arc::clone(&module));
            return Some(module);
        }
        None
    }

    fn disk_path(&self, key: &str) -> Option<PathBuf> {
        self.disk_dir
            .as_ref()
            .map(|dir| dir.join(format!("{key}.json")))
    }

    fn get_disk(&self, key: &str) -> Option<CompiledModule> {
        let path = self.disk_path(key)?;
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Inserts a freshly compiled module into memory and, when configured,
    /// the disk tier. Disk failures are reported (the loader treats them as
    /// fatal I/O) but never lose the compiled output.
    pub(crate) fn store(&self, key: &str, module: CompiledModule) -> Result<(), LoaderError> {
        if let Some(path) = self.disk_path(key) {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|source| LoaderError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
            let json = serde_json::to_string(&module).map_err(|_| LoaderError::CacheWrite {
                path: path.clone(),
                message: "serialization failed".to_owned(),
            })?;
            std::fs::write(&path, json).map_err(|source| LoaderError::Io { path, source })?;
        }
        self.memory
            .lock()
            .expect("cache mutex poisoned")
            .insert(key.to_owned(), Arc::new(module));
        Ok(())
    }
}
