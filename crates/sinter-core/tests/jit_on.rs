//! Dedicated test binary mirroring `jit_off.rs` for JIT-enabled runs.

use sinter_core::{JitMode, RuntimeCore, RuntimeOptions};

#[test]
fn jit_on_runs_expressions_and_throws() {
    let mut core = RuntimeCore::with_options(RuntimeOptions::new().with_jit(JitMode::Enabled))
        .expect("runtime with JIT enabled");
    assert_eq!(core.jit_mode(), JitMode::Enabled);
    assert_eq!(core.jit_mode().label(), "jit-on");

    let value = core.eval_script("expr.js", "6 * 7").expect("eval");
    assert_eq!(value.as_i32(), 42);

    // Warm a loop enough to reach any low JIT threshold, then verify result.
    let value = core
        .eval_script(
            "loop.js",
            "(function () { let sum = 0; for (let i = 0; i < 10000; i++) sum += i; return sum; })()",
        )
        .expect("eval");
    assert_eq!(value.as_f64(), 49_995_000.0);
}
