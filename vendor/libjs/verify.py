#!/usr/bin/env python3
"""Verify the pinned LibJS engine inputs (no network, never "latest").

What is checked
---------------
1. `vendor/libjs/revision.lock` is self-consistent (schema, hex digests,
   release tag == "libjs-<ladybird revision>-<first 12 hex of recipe>").
2. The workspace `Cargo.toml` pins `libjs-sys` to exactly the recorded git rev.
3. `vendor/libjs/sha256sums` lists exactly the five upstream target archives
   with well-formed digests.
4. Any cached or locally supplied native archive matches its recorded digest.
5. Optionally (`--engine-checkout DIR`) an upstream checkout of the pinned rev
   agrees with the revision and the engine snapshot recorded here.

Exit status is non-zero on the first failed check: a drift must break the build,
not silently downgrade reproducibility.

Usage:
    python3 vendor/libjs/verify.py
    python3 vendor/libjs/verify.py --engine-checkout ../libjs-sys
    python3 vendor/libjs/verify.py --print-metadata   # emits DEP_LIBJS_* lines
"""

from __future__ import annotations

import argparse
import hashlib
import os
import pathlib
import re
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parents[2]
VENDOR = ROOT / "vendor" / "libjs"
TARGETS = (
    "aarch64-apple-darwin",
    "aarch64-unknown-linux-gnu",
    "x86_64-apple-darwin",
    "x86_64-pc-windows-msvc",
    "x86_64-unknown-linux-gnu",
)
HEX40 = re.compile(r"^[0-9a-f]{40}$")
HEX64 = re.compile(r"^[0-9a-f]{64}$")


class VerifyError(RuntimeError):
    pass


def check(condition: bool, message: str) -> None:
    if not condition:
        raise VerifyError(message)


def sha256_file(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def load_revision_lock() -> dict:
    import json

    lock = json.loads((VENDOR / "revision.lock").read_text(encoding="utf-8"))
    check(lock.get("schema") == 1, "revision.lock: unsupported schema")
    rev = lock["libjs_sys"]["rev"]
    check(bool(HEX40.match(rev)), "revision.lock: libjs_sys.rev is not a 40-hex commit")
    check(
        bool(HEX40.match(lock["ladybird_revision"])),
        "revision.lock: ladybird_revision is not a 40-hex commit",
    )
    check(
        bool(HEX64.match(lock["engine_snapshot"])),
        "revision.lock: engine_snapshot is not a 64-hex digest",
    )
    release = lock["native_release"]
    recipe = release["recipe"]
    check(bool(HEX64.match(recipe)), "revision.lock: native_release.recipe is not a 64-hex digest")
    expected_tag = f"libjs-{lock['ladybird_revision']}-{recipe[:12]}"
    check(
        release["tag"] == expected_tag,
        f"revision.lock: release tag {release['tag']!r} != {expected_tag!r}",
    )
    return lock


def load_sum_file() -> dict[str, str]:
    sums: dict[str, str] = {}
    for raw in (VENDOR / "sha256sums").read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        digest, _, name = line.partition("  ")
        check(bool(HEX64.match(digest)), f"sha256sums: malformed digest in {raw!r}")
        check(name not in sums, f"sha256sums: duplicate entry for {name}")
        sums[name] = digest
    expected = {f"{target}{'.zip' if target.endswith('windows-msvc') else '.tar.gz'}" for target in TARGETS}
    check(
        set(sums) == expected,
        f"sha256sums: entries {sorted(sums)} != expected {sorted(expected)}",
    )
    return sums


def check_workspace_pin(lock: dict) -> None:
    manifest = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    deps = manifest.get("workspace", {}).get("dependencies", {})
    pin = deps.get("libjs-sys-upstream")
    check(pin is not None, "Cargo.toml: workspace.dependencies.libjs-sys-upstream is missing")
    check(pin.get("package") == "libjs-sys", "Cargo.toml: libjs-sys-upstream must alias package libjs-sys")
    check(
        pin.get("git") == lock["libjs_sys"]["repository"],
        "Cargo.toml: libjs-sys-upstream git URL differs from revision.lock",
    )
    check(
        pin.get("rev") == lock["libjs_sys"]["rev"],
        f"Cargo.toml: libjs-sys-upstream rev {pin.get('rev')!r} != revision.lock rev",
    )


def check_cached_archives(sums: dict[str, str]) -> int:
    """Verify archives already present in the Cargo cache. Missing ones are not an error:
    the upstream build script downloads them on first build (and checks the digest itself)."""
    cache_dirs = []
    if env_dir := os.environ.get("LIBJS_CACHE_DIR"):
        cache_dirs.append(pathlib.Path(env_dir))
    if cargo_home := os.environ.get("CARGO_HOME"):
        cache_dirs.append(pathlib.Path(cargo_home) / "libjs-cache")
    cache_dirs.append(pathlib.Path.home() / ".cargo" / "libjs-cache")

    verified = 0
    for name, digest in sums.items():
        candidates = [d / digest / name for d in cache_dirs]
        for candidate in candidates:
            if candidate.is_file():
                actual = sha256_file(candidate)
                check(
                    actual == digest,
                    f"cached archive {candidate} has sha256 {actual}, expected {digest}",
                )
                verified += 1
                break
    return verified


def check_engine_checkout(checkout: pathlib.Path, lock: dict) -> None:
    import json

    artifacts = json.loads((checkout / "artifacts.lock.json").read_text(encoding="utf-8"))
    check(
        artifacts["ladybird"] == lock["ladybird_revision"],
        "checkout artifacts.lock.json: ladybird revision differs from revision.lock",
    )
    check(
        artifacts["release"] == lock["native_release"]["tag"],
        "checkout artifacts.lock.json: release differs from revision.lock",
    )
    check(
        artifacts["recipe"] == lock["native_release"]["recipe"],
        "checkout artifacts.lock.json: recipe differs from revision.lock",
    )
    snapshot = sha256_file(checkout / "engine.lock.json")
    check(
        snapshot == lock["engine_snapshot"],
        f"checkout engine.lock.json sha256 {snapshot} != recorded engine_snapshot",
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--engine-checkout", type=pathlib.Path, default=None)
    parser.add_argument(
        "--print-metadata",
        action="store_true",
        help="print DEP_LIBJS_* lines for build scripts instead of the human summary",
    )
    args = parser.parse_args()

    try:
        lock = load_revision_lock()
        sums = load_sum_file()
        check_workspace_pin(lock)
        verified = check_cached_archives(sums)
        if args.engine_checkout is not None:
            check_engine_checkout(args.engine_checkout, lock)
    except VerifyError as error:
        print(f"verify failed: {error}", file=sys.stderr)
        return 1

    if args.print_metadata:
        print(f"DEP_LIBJS_REVISION={lock['ladybird_revision']}")
        print(f"DEP_LIBJS_ENGINE_SNAPSHOT={lock['engine_snapshot']}")
        print(f"DEP_LIBJS_RELEASE={lock['native_release']['tag']}")
        print(f"DEP_LIBJS_RECIPE={lock['native_release']['recipe']}")
        print(f"DEP_LIBJS_LIBJS_SYS_REV={lock['libjs_sys']['rev']}")
        return 0

    print(
        "libjs pin ok: libjs-sys {rev} / ladybird {ladybird} / snapshot {snapshot} / {cached} cached archive(s) verified".format(
            rev=lock["libjs_sys"]["rev"][:12],
            ladybird=lock["ladybird_revision"][:12],
            snapshot=lock["engine_snapshot"][:12],
            cached=verified,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
