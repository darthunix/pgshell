use std::process::Command;

/// Requires initdb, pg_ctl and psql in PATH.
fn test(args: &[&str]) {
    let status = Command::new("bash")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/test.sh"))
        .arg(env!("CARGO_BIN_EXE_pgshell"))
        .args(args)
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn roundtrip() {
    test(&[]);
}

#[test]
#[ignore = "waits for timeouts of a minute"]
fn slow() {
    test(&["slow"]);
}
