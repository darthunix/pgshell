//! Runs psql: the command with its arguments comes from the PGSHELL_PSQL environment variable.

use std::io::{self, Write};
use std::process::{ChildStdout, Command, Stdio};
use std::thread;

/// Settings go through stdin rather than arguments, so they apply even if the user's command
/// ends with a database name, after which psql may not parse flags.
const SETTINGS: &[u8] = b"\\set ON_ERROR_STOP on
\\set QUIET on
\\pset format unaligned
\\pset tuples_only on
";

/// Runs psql, feeds it the SQL from `script` and hands its output to `output`.
///
/// Writing happens in a separate thread to avoid a deadlock when both pipes are full.
pub fn run<T>(
    script: impl FnOnce(&mut dyn Write) -> io::Result<()> + Send,
    output: impl FnOnce(ChildStdout) -> io::Result<T>,
) -> io::Result<T> {
    // The command is parsed by sh, so quoting works: `ssh host psql "my db"`.
    let mut shell = std::env::var_os("PGSHELL_PSQL").unwrap_or_else(|| "psql".into());
    shell.push(" \"$@\"");
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(shell)
        .args(["sh", "-X"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let stdout = child.stdout.take().expect("stdout is piped");

    let (sent, received) = thread::scope(|s| {
        let writer = s.spawn(move || {
            stdin.write_all(SETTINGS)?;
            script(&mut stdin)
        });
        let received = output(stdout);
        (
            writer.join().expect("writer thread does not panic"),
            received,
        )
    });
    let status = child.wait()?;

    // BrokenPipe means psql exited early: the cause is in its exit status.
    let (sent, broken) = match sent {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => (Ok(()), Err(e)),
        sent => (sent, Ok(())),
    };
    sent?;
    let received = received?;
    if !status.success() {
        // psql has already printed the error itself to stderr.
        return Err(io::Error::other(format!("psql failed ({status})")));
    }
    broken.map(|()| received)
}
