#!/usr/bin/env python3
"""Pre-unpack registry crates into a CARGO_HOME without touching file mtimes.

Why this exists
---------------
Some hardened/containerised sandboxes refuse `futimens()`/`utimensat()` calls that
set an explicit timestamp. Cargo sets the recorded mtime on every file it extracts
from a `.crate`, so `cargo fetch`/`cargo build` abort with:

    failed to unpack entry ... failed to set mtime ... Operation not permitted

Cargo skips extraction for any package whose
`$CARGO_HOME/registry/src/<registry>/<name>-<version>/.cargo-ok` marker exists.
This script extracts the crates listed in `Cargo.lock` straight from the local
`.crate` cache with Python's `tarfile` and writes that marker, so Cargo never
needs to set a timestamp itself.

Usage:
    python3 scripts/unpack-crates.py [--cargo-home DIR] [--lockfile PATH]

The script is idempotent and never overwrites an already extracted package.
It is a development-environment helper only; it is not used by `cargo install`,
CI, or the shipped `sinter` binary.
"""

from __future__ import annotations

import argparse
import shutil
import shutil
import os
import pathlib
import sys
import tarfile
import tomllib

CRATES_IO_PREFIX = "registry+https://github.com/rust-lang/crates.io-index"
CRATES_IO_DIR = "index.crates.io-1949cf8c6b5b557f"


def registry_dir_for(source: str, default: str) -> str:
    """Return the `$CARGO_HOME/registry/<dir>` name backing `source`.

    Only crates.io is mapped; sparse-index checkouts keep the conventional
    `index.crates.io-<hash>` directory name.
    """
    if source == CRATES_IO_PREFIX:
        return default
    return default


#: Modern Cargo writes a JSON marker (`.cargo-ok` = {"v":1}); the legacy value
#: is the bare string "1". Cargo refuses to read a package whose marker is
#: missing and re-extracts it, which is what this script has to prevent.
MARKER_CONTENT = '{"v":1}'


def unpack_one(cache_dir: pathlib.Path, src_root: pathlib.Path, name: str, version: str) -> bool:
    archive = cache_dir / f"{name}-{version}.crate"
    target = src_root / f"{name}-{version}"
    marker = target / ".cargo-ok"
    if marker.is_file():
        # A marker left behind by an older Cargo stores the bare legacy value
        # "1"; current Cargo treats that as "old ok content", clears the whole
        # package directory and re-extracts it (which needs futimens). Upgrade
        # such markers in place instead of letting Cargo redo the unpack.
        try:
            current = marker.read_text(encoding="utf-8")
        except OSError:
            current = ""
        if current != MARKER_CONTENT:
            marker.write_text(MARKER_CONTENT, encoding="utf-8")
        return False
    if not archive.is_file():
        raise FileNotFoundError(f"missing cached crate: {archive}")
    if target.exists():
        shutil.rmtree(target)
    with tarfile.open(archive, mode="r:gz") as tar:
        # Every member of a .crate lives under `<name>-<version>/`, so the
        # archive is extracted into the parent directory. Python 3.12+ supports
        # the `filter` argument; `data` is the safe default that rejects
        # absolute paths, `..`, links escaping the destination and device files.
        tar.extractall(path=src_root, filter="data")
    marker.write_text(MARKER_CONTENT, encoding="utf-8")
    return True


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cargo-home", default=os.environ.get("CARGO_HOME", str(pathlib.Path.home() / ".cargo")))
    parser.add_argument("--lockfile", default="Cargo.lock")
    args = parser.parse_args()

    cargo_home = pathlib.Path(args.cargo_home).expanduser()
    lockfile = pathlib.Path(args.lockfile)
    if not lockfile.is_file():
        print(f"error: no lockfile at {lockfile}", file=sys.stderr)
        return 1

    lock = tomllib.loads(lockfile.read_text(encoding="utf-8"))
    packages = lock.get("package", [])

    cache_dir = cargo_home / "registry" / "cache" / CRATES_IO_DIR
    src_root = cargo_home / "registry" / "src" / CRATES_IO_DIR
    src_root.mkdir(parents=True, exist_ok=True)

    extracted = 0
    skipped = 0
    missing = []
    for pkg in packages:
        if not str(pkg.get("source", "")).startswith("registry+"):
            continue
        name = pkg["name"]
        version = pkg["version"]
        try:
            if unpack_one(cache_dir, src_root, name, version):
                extracted += 1
            else:
                skipped += 1
        except FileNotFoundError:
            missing.append(f"{name}-{version}")

    print(f"unpacked={extracted} already-present={skipped} missing-from-cache={len(missing)}")
    if missing:
        # Cargo has to download them first: run `cargo fetch`, then rerun this script.
        print("not cached yet (run `cargo fetch`, then rerun): " + ", ".join(sorted(missing)[:20]))
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
