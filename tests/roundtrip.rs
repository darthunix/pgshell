use std::process::Command;

/// Нужны initdb, pg_ctl и psql в PATH.
#[test]
fn roundtrip() {
    let status = Command::new("bash")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/test.sh"))
        .arg(env!("CARGO_BIN_EXE_pgfile"))
        .status()
        .unwrap();
    assert!(status.success());
}
