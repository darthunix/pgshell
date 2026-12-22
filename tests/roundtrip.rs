use std::process::Command;

/// Requires initdb, pg_ctl and psql in PATH.
#[test]
fn roundtrip() {
    let status = Command::new("bash")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/test.sh"))
        .arg(env!("CARGO_BIN_EXE_pgshell"))
        .status()
        .unwrap();
    assert!(status.success());
}
