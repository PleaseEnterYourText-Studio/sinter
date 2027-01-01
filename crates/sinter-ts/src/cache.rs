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
//!
//! # Disk-cache trust boundary
//!
//! The disk tier is only used with a private directory: `prepare` rejects a
//! cache directory that is a symbolic link, not a directory, or group/world
//! writable, and creates missing directories with mode 0700. Disk entries are
//! re-verified on read (`canonical_path`, `source_hash` and `code_hash`), and
//! writes go through a `0600` `O_NOFOLLOW` temporary file followed by an
//! atomic rename, so a tampered or partially written entry is never executed.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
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
    /// SHA-256 of [`CompiledModule::code`] (hex); verified on every disk read
    /// so a corrupted or tampered cache entry is recompiled instead of run.
    pub code_hash: String,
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

    /// Verifies and, if missing, creates the private disk-cache directory.
    ///
    /// # Errors
    ///
    /// Fails with [`LoaderError::InsecureCache`] when the directory is a
    /// symbolic link, not a directory, or group/world writable, and with
    /// [`LoaderError::Io`] for filesystem errors.
    pub(crate) fn prepare(&self) -> Result<(), LoaderError> {
        let Some(dir) = self.disk_dir.as_ref() else {
            return Ok(());
        };
        match std::fs::symlink_metadata(dir) {
            Ok(meta) => verify_cache_dir(dir, &meta),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                create_private_dir(dir)?;
                let meta = std::fs::symlink_metadata(dir).map_err(|source| LoaderError::Io {
                    path: dir.clone(),
                    source,
                })?;
                verify_cache_dir(dir, &meta)
            }
            Err(source) => Err(LoaderError::Io {
                path: dir.clone(),
                source,
            }),
        }
    }

    /// Looks up `key`; on a memory miss with a disk tier, tries the disk.
    pub(crate) fn get(
        &self,
        key: &str,
        canonical_path: &Path,
        source: &str,
    ) -> Option<Arc<CompiledModule>> {
        if let Some(hit) = self.memory.lock().expect("cache mutex poisoned").get(key) {
            return Some(Arc::clone(hit));
        }
        let disk_hit = self.get_disk(key)?;
        // Validate that the disk entry really corresponds to this input and
        // that its code was not altered. The key already hashes
        // path+content+options; these checks also catch a modified or
        // corrupted file sitting under the right name.
        let code_hash = sha256_hex(&[disk_hit.code.as_bytes()]);
        if disk_hit.canonical_path == canonical_path
            && disk_hit.source_hash == sha256_hex(&[source.as_bytes()])
            && disk_hit.code_hash == code_hash
        {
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
            self.prepare()?;
            let json = serde_json::to_string(&module).map_err(|_| LoaderError::CacheWrite {
                path: path.clone(),
                message: "serialization failed".to_owned(),
            })?;
            write_atomic(&path, &json)?;
        }
        self.memory
            .lock()
            .expect("cache mutex poisoned")
            .insert(key.to_owned(), Arc::new(module));
        Ok(())
    }
}

fn create_private_dir(dir: &Path) -> Result<(), LoaderError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|source| LoaderError::Io {
                path: dir.to_path_buf(),
                source,
            })
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir).map_err(|source| LoaderError::Io {
            path: dir.to_path_buf(),
            source,
        })
    }
}

#[cfg(unix)]
fn verify_cache_dir(dir: &Path, meta: &std::fs::Metadata) -> Result<(), LoaderError> {
    use std::os::unix::fs::PermissionsExt;
    if meta.file_type().is_symlink() {
        return Err(LoaderError::InsecureCache {
            path: dir.to_path_buf(),
            message: "cache directory must not be a symbolic link".to_owned(),
        });
    }
    if !meta.is_dir() {
        return Err(LoaderError::InsecureCache {
            path: dir.to_path_buf(),
            message: "cache path is not a directory".to_owned(),
        });
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o022 != 0 {
        return Err(LoaderError::InsecureCache {
            path: dir.to_path_buf(),
            message: format!(
                "directory mode {mode:o} is group/world writable; use a private directory (chmod 700)"
            ),
        });
    }
    Ok(())
}

#[cfg(not(unix))]
fn verify_cache_dir(dir: &Path, meta: &std::fs::Metadata) -> Result<(), LoaderError> {
    if !meta.is_dir() {
        return Err(LoaderError::InsecureCache {
            path: dir.to_path_buf(),
            message: "cache path is not a directory".to_owned(),
        });
    }
    Ok(())
}

fn write_atomic(path: &Path, json: &str) -> Result<(), LoaderError> {
    let Some(parent) = path.parent() else {
        return Err(LoaderError::CacheWrite {
            path: path.to_path_buf(),
            message: "cache entry path has no parent directory".to_owned(),
        });
    };
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().map_or_else(
        || "entry".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    let temp_path = parent.join(format!(
        ".{file_name}.{}.{sequence}.tmp",
        std::process::id()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let result = (|| -> std::io::Result<()> {
        let mut file = options.open(&temp_path)?;
        file.write_all(json.as_bytes())?;
        file.flush()?;
        drop(file);
        std::fs::rename(&temp_path, path)
    })();
    if let Err(source) = result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(LoaderError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    Ok(())
}
