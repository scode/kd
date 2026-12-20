//! Exercise the installed CLI contract from outside the checkout.

use std::process::Command;

/// An agent should be able to read the entire guide before it has a key.
/// Give only the child an empty home so a developer's key cannot mask a
/// credential lookup or make the test reach a real account.
#[test]
fn instructions_work_before_setup() {
    let empty = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_kd"))
        .args(["nomac", "instructions"])
        .current_dir(empty.path())
        .env("HOME", empty.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, include_bytes!("../docs/nomac.md"));
    assert!(output.stderr.is_empty());
}
