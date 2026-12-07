#![cfg(all(target_os = "macos", feature = "lab", debug_assertions))]

#[test]
fn org_2111_continue_draft() {
    let mut run = std::process::Command::new("python3");
    run.arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/org_2111_continue_draft.py"))
        .arg(env!("CARGO_BIN_EXE_inbox"));
    let status = run.status().expect("run the fictional Rune fixture with python3");
    assert!(status.success(), "fictional Rune replay exited with {status}");
}
