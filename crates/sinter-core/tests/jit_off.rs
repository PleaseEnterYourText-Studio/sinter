//! Dedicated test binary: freezing the process-wide JIT mode is only possible
//! before the first VM exists, and each integration test file runs in its own
//! process.

use sinter_core::{JitMode, RuntimeCore, RuntimeOptions, SinterError};

#[test]
fn jit_off_runs_expressions_and_throws() {
    let mut core = RuntimeCore::with_options(RuntimeOptions::new().with_jit(JitMode::Disabled))
        .expect("runtime with JIT disabled");
    assert_eq!(core.jit_mode(), JitMode::Disabled);
    assert_eq!(core.jit_mode().label(), "jit-off");

    let value = core.eval_script("expr.js", "6 * 7").expect("eval");
    assert_eq!(value.as_i32(), 42);

    let err = core
        .eval_script("throw.js", "throw new Error('jit-off still throws')")
        .unwrap_err();
    assert!(matches!(err, SinterError::Exception { .. }));
}
