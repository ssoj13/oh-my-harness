//! Integration test executing `omh hook test` (22 subprocess contract checks
//! across `antigravity`, `claude`, and `cursor` dialects) against the compiled
//! `omh` binary.

use std::process::Command;

#[test]
fn real_omh_binary_passes_all_dialect_hook_contracts() {
    let bin = env!("CARGO_BIN_EXE_omh");
    let output = Command::new(bin)
        .args(["hook", "test"])
        .output()
        .expect("failed to execute `omh hook test`");

    assert!(
        output.status.success(),
        "`omh hook test` failed (status={:?}):\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
