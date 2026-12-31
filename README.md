# Sinter

**Sinter（烧结）** is a Deno-style JavaScript host runtime that binds a pinned
LibJS engine to Rust: the engine and Rust are welded together at compile time,
while everything around them (HTTP, TLS, timers, modules) is composed from
existing high-performance crates rather than rewritten.

- Design document: [`libjs-rust-host-design.md`](libjs-rust-host-design.md)
- Engine revision is pinned in [`vendor/libjs/revision.lock`](vendor/libjs/revision.lock)

## Current status

Week 1 and the synchronous half of Week 2 of the design plan are implemented
and tested:

| Area | State |
|---|---|
| Pinned engine verification (`vendor/libjs/verify.py`) | Done |
| `sinter-libjs` attach/VM guard, `!Send`, JIT mode switch | Done, tested |
| `sinter-core` `RuntimeCore::eval_script`, error handling, microtask drain | Done, tested |
| `OpState` monotonic `rid` resource table | Done, tested |
| Sync ops exposed as `Deno.core.ops.*`, `Extension` registration | Done, tested |
| Host event loop timers (`schedule`/`cancel`/`wake`/`unsupported`) | Done, tested |
| JIT on/off comparison in the same binary | Done via `RuntimeOptions::with_jit` |
| Async ops: pending promises, completion channel, settlement in `poll_event_loop` | Done, tested |
| Cancellation (`AbortSignal`), bounded completion queue, backpressure | Not yet |
| `sinter-ts`, `sinter-web`, `sinter-node-lite`, `sinter-cli` | Not started |

Detailed status and gaps: [`docs/status.md`](docs/status.md).
Spike results behind these decisions: [`docs/spikes.md`](docs/spikes.md).

## Repository layout

```
.
├── Cargo.toml                  workspace (resolver = 3, pinned dependency versions)
├── rust-toolchain.toml         pinned toolchain (1.98.0)
├── libjs-rust-host-design.md   architecture and delivery plan
├── crates/
│   ├── sinter-libjs/           only crate touching the LibJS engine boundary
│   └── sinter-core/            RuntimeCore, OpState, ops, Extension, EventLoop,
│                               async-op completion channel
├── docs/                       architecture, status, spikes, op authoring guide
├── scripts/
│   ├── check-deps.py           enforces the dependency direction DAG
│   └── unpack-crates.py        offline helper for environments that cannot
│                               unpack crates through cargo directly
└── vendor/libjs/
    ├── revision.lock           pinned libjs-sys commit + engine snapshot
    ├── sha256sums              archive hashes
    └── verify.py               fails the build on revision/snapshot drift
```

Dependency direction (enforced by `scripts/check-deps.py`):

```
sinter-cli ──► sinter-web ──► sinter-core ──► sinter-libjs ──► tukijs/libjs-sys
    │               │
    ├──► sinter-node-lite ──► sinter-core
    └──► sinter-ts ─────────► sinter-core
```

## Build and test

The toolchain is pinned by `rust-toolchain.toml`; install it once with:

```sh
rustup toolchain install 1.98.0 --profile minimal --component rustfmt,clippy
```

Then:

```sh
cargo build --locked
cargo test --locked -p sinter-libjs -p sinter-core
cargo fmt --check
cargo clippy --locked -p sinter-libjs -p sinter-core -- -D warnings
python3 vendor/libjs/verify.py
python3 scripts/check-deps.py
```

The pinned engine builds a native archive on first compile, so the first build
takes several minutes and needs disk space; subsequent builds are incremental.

## Quick API example

```rust
use sinter_core::{RuntimeCore, SinterError};

fn main() -> Result<(), SinterError> {
    let mut core = RuntimeCore::new()?;
    let value = core.eval_script("answer.js", "6 * 7")?;
    assert_eq!(value.as_i32(), 42);
    Ok(())
}
```

Registering host functionality is done through `Extension` and ops; see
[`docs/op-authoring.md`](docs/op-authoring.md).

## Key invariants

- **One VM, one thread.** `RuntimeCore` is `!Send + !Sync`; GC handles never
  cross threads. Cross-thread communication will use messages and `Bytes`
  frames once async ops land.
- **`OpState` holds Rust resources only.** GC handles are rooted with
  `CellRoot` on the owning thread for short scopes.
- **`unsafe` is confined** to `sinter-libjs` and the small op capture / event
  loop callback shims in `sinter-core`, each with a `SAFETY` comment.
- **`rid` values are monotonic and never reused**, eliminating ABA between old
  and new resources.
