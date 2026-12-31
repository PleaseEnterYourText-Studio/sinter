#!/usr/bin/env python3
"""Enforce the compile-time dependency direction of the Sinter workspace.

Rules (see libjs-rust-host-design.md section 1.2):

* ``sinter-libjs`` is the only crate allowed to touch the engine: it must not
  depend on any other ``sinter-*`` crate.
* ``sinter-core`` must never reach ``sinter-web``, ``sinter-node-lite``,
  ``sinter-ts`` or ``sinter-cli`` transitively. Upper layers depend on
  ``sinter-core`` via the ``Extension`` trait, never the other way around.

The script reads the resolved graph from ``cargo metadata --locked`` and exits
non-zero with the offending dependency path when a rule is violated.
"""

from __future__ import annotations

import json
import subprocess
import sys
from collections import deque

# (package that must stay isolated, packages it must not reach)
RULES = [
    (
        "sinter-libjs",
        {"sinter-core", "sinter-web", "sinter-node-lite", "sinter-ts", "sinter-cli"},
    ),
    (
        "sinter-core",
        {"sinter-web", "sinter-node-lite", "sinter-ts", "sinter-cli"},
    ),
]


def load_metadata() -> dict:
    command = ["cargo", "metadata", "--locked", "--offline", "--format-version", "1"]
    try:
        output = subprocess.run(
            command,
            check=True,
            capture_output=True,
            text=True,
        ).stdout
    except FileNotFoundError:
        print("error: cargo not found on PATH", file=sys.stderr)
        raise SystemExit(2)
    except subprocess.CalledProcessError as error:
        print("error: `cargo metadata` failed:", file=sys.stderr)
        print(error.stderr.strip(), file=sys.stderr)
        raise SystemExit(2)
    return json.loads(output)


def main() -> int:
    metadata = load_metadata()
    name_by_id = {package["id"]: package["name"] for package in metadata["packages"]}
    graph = {
        node["id"]: [(dep["pkg"], dep.get("name", name_by_id.get(dep["pkg"], "?")))
                     for dep in node.get("deps", [])]
        for node in metadata["resolve"]["nodes"]
    }

    workspace_names = {package["name"] for package in metadata["packages"]}
    failures = []

    for source_name, forbidden in RULES:
        if source_name not in workspace_names:
            print(f"skip: {source_name} is not in the workspace yet")
            continue
        source_ids = [pkg_id for pkg_id, name in name_by_id.items() if name == source_name]
        for source_id in source_ids:
            # BFS keeping parent pointers so the failure names the whole path.
            parents: dict[str, str | None] = {source_id: None}
            queue = deque([source_id])
            hit: str | None = None
            while queue and hit is None:
                current = queue.popleft()
                for dep_id, _ in graph.get(current, []):
                    if dep_id in parents:
                        continue
                    dep_name = name_by_id.get(dep_id, "?")
                    parents[dep_id] = current
                    if dep_name in forbidden:
                        hit = dep_id
                        break
                    queue.append(dep_id)
            if hit is not None:
                path = []
                node = hit
                while node is not None:
                    path.append(name_by_id.get(node, "?"))
                    node = parents[node]
                path.reverse()
                failures.append(
                    f"{source_name} must not depend on {name_by_id.get(hit, '?')}: "
                    + " -> ".join(path)
                )

    if failures:
        for failure in failures:
            print(f"error: {failure}", file=sys.stderr)
        return 1

    checked = ", ".join(name for name, _ in RULES if name in workspace_names)
    print(f"dependency direction OK (checked: {checked})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
