//! Runs psql: the command with its arguments comes from the PGSHELL_PSQL environment variable.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Settings go through stdin rather than arguments: the command may be a psql look-alike
/// that takes no psql flags.
const SETTINGS: &[u8] = b"\\set ON_ERROR_STOP on
\\set QUIET on
\\timing off
\\pset format unaligned
\\pset tuples_only on
\\pset expanded off
\\pset fieldsep '|'
";

/// A wrapper may return to a session where an interrupted run left a transaction open, and
/// our commit would then save its remains. The message level hides the usual warning that
/// there is nothing to roll back.
const ROLLBACK: &[u8] = b"set client_min_messages = error;
rollback;
reset client_min_messages;
";

/// The settings are what our literals and the parsing of bytea rely on.
const BEGIN: &[u8] = b"begin;
set local standard_conforming_strings = on;
set local bytea_output = hex;
";

/// SQL condition that holds in the session a run began in. A wrapper may go on with a new
/// psql when the old one is lost, and with it our transaction: there this raises an error,
/// so a statement that relies on the ones before it must not run without it.
pub const SAME_SESSION: &str = "current_setting('pgshell.run') <> ''";

/// An id that no other run uses, safe inside an SQL literal.
pub fn unique_id() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    format!(
        "{}-{}",
        std::process::id(),
        now.unwrap_or_default().as_nanos()
    )
}

fn spawn() -> io::Result<(Child, ChildStdin, ChildStdout)> {
    // The command is parsed by sh, so quoting works: `ssh host psql "my db"`.
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(std::env::var_os("PGSHELL_PSQL").unwrap_or_else(|| "psql -X".into()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let stdin = child.stdin.take().expect("stdin is piped");
    let stdout = child.stdout.take().expect("stdout is piped");
    Ok((child, stdin, stdout))
}

/// The first input of a psql that stays open between queries and goes on after an error.
fn session_settings() -> Vec<u8> {
    let mut sql = [
        SETTINGS,
        b"\\set ON_ERROR_STOP off\n\\set SHOW_CONTEXT never\n",
        ROLLBACK,
    ]
    .concat();
    let run = format!(
        "set standard_conforming_strings = on; set pgshell.run = '{}';\n",
        unique_id()
    );
    sql.extend(run.as_bytes());
    sql
}

/// A psql that stays open between queries. It goes on after an error of the server.
pub struct Session {
    child: Child,
    /// None once the session is being closed.
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl Session {
    pub fn open() -> io::Result<Self> {
        let (child, stdin, stdout) = spawn()?;
        let mut session = Session {
            child,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
        };
        session.ask(&session_settings(), |_| ())?;
        Ok(session)
    }

    /// Runs `sql`, which must fit into a pipe and end with a complete statement, passes the output to `on_line` line by line
    /// and returns what it returned last.
    pub fn ask<T: Default>(
        &mut self,
        sql: &[u8],
        mut on_line: impl FnMut(&[u8]) -> T,
    ) -> io::Result<T> {
        let ended = || io::Error::other("psql exited, the session is over");
        let mark = format!("pgshell-done-{}", unique_id());
        let stdin = self.stdin.as_mut().expect("open until dropped");
        stdin
            .write_all(sql)
            .and_then(|()| writeln!(stdin, "\\echo {mark}"))
            .map_err(|_| ended())?;
        let (mut line, mut last) = (Vec::new(), T::default());
        loop {
            line.clear();
            if self.stdout.read_until(b'\n', &mut line)? == 0 {
                return Err(ended());
            }
            if line.trim_ascii() == mark.as_bytes() {
                return Ok(last);
            }
            last = on_line(&line);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // The end of its input is what makes psql exit.
        self.stdin = None;
        let _ = self.child.wait();
    }
}

/// The longest line of an answer in a `Link`, with its end.
const LINE: usize = 64 * 1024;

/// How often a wait looks around: at the clock and for an interrupt.
pub const TICK: Duration = Duration::from_millis(100);

/// A session whose every wait can be cut short, even if a wrapper is stuck: threads of
/// their own write to psql and read from it, and nobody waits for them.
pub struct Link {
    child: Child,
    /// None once the session is being closed.
    queries: Option<Sender<Vec<u8>>>,
    lines: Receiver<io::Result<Vec<u8>>>,
}

impl Link {
    /// Fails if psql does not answer while its input is open.
    pub fn open(timeout: Duration, interrupt: &AtomicBool) -> io::Result<Self> {
        let (child, mut stdin, stdout) = spawn()?;
        let (queries, sql) = mpsc::channel::<Vec<u8>>();
        // An error means that psql has exited, and the other thread will see that too.
        thread::spawn(move || sql.iter().try_for_each(|sql| stdin.write_all(&sql)));
        let (sender, lines) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut stdout = BufReader::new(stdout);
            loop {
                let line = read_line(&mut stdout);
                let last = !matches!(&line, Ok(line) if !line.is_empty());
                if sender.send(line).is_err() || last {
                    return;
                }
            }
        });
        // Without autocommit the whole stream would be one transaction.
        let sql = [&session_settings()[..], b"\\set AUTOCOMMIT on\n"].concat();
        queries.send(sql).expect("the thread has just started");
        let mut link = Link {
            child,
            queries: Some(queries),
            lines,
        };
        match link.ask(b"'ok'", timeout, interrupt)? {
            Some(_) => Ok(link),
            None => Err(io::Error::other("psql cannot run a query")),
        }
    }

    /// Returns the value of an SQL expression, which must be one line, or None if the
    /// server reported an error. After an Err the session may still answer the next query.
    pub fn ask(
        &mut self,
        expression: &[u8],
        timeout: Duration,
        interrupt: &AtomicBool,
    ) -> io::Result<Option<Vec<u8>>> {
        let ended = || io::Error::other("psql exited, the session is over");
        let mark = format!("pgshell-done-{}", unique_id());
        let sql = [
            format!("select '{mark} ' || ").as_bytes(),
            expression,
            format!(";\n\\echo {mark}\n").as_bytes(),
        ]
        .concat();
        let queries = self.queries.as_ref().expect("open until dropped");
        queries.send(sql).map_err(|_| ended())?;
        let (start, mut answer) = (Instant::now(), None);
        loop {
            if interrupt.load(Ordering::Relaxed) {
                return Err(io::Error::other("interrupted"));
            }
            if start.elapsed() >= timeout {
                return Err(io::Error::other(format!(
                    "no answer from psql in {} s; it must answer each query at once, \
                     without waiting for the end of its input",
                    timeout.as_secs()
                )));
            }
            let line = match self.lines.recv_timeout(TICK) {
                Ok(line) => line?,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Err(ended()),
            };
            if line.is_empty() {
                return Err(ended());
            }
            let line = line.trim_ascii();
            match line.strip_prefix(mark.as_bytes()) {
                Some(b"") => return Ok(answer),
                Some(value) => answer = Some(value.trim_ascii().to_vec()),
                // Also skips the answer to an earlier query that was not waited for.
                None if line.is_empty() || line.starts_with(b"pgshell-done-") => {}
                // An error of the server, which some wrappers put into the output.
                None => eprintln!("{}", String::from_utf8_lossy(line)),
            }
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        // The end of its input is what makes psql exit, but a wrapper may ignore it.
        self.queries = None;
        for ms in [1, 2, 5, 10, 20, 50, 100, 200, 300, 300] {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(ms));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Reads a line with its end; an empty one means the end of the input.
fn read_line(input: &mut impl BufRead) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    input.take(LINE as u64).read_until(b'\n', &mut line)?;
    if line.len() == LINE && line.last() != Some(&b'\n') {
        return Err(io::Error::other("psql returned a line longer than 64 KiB"));
    }
    Ok(line)
}

/// Runs the SQL from `script` in one transaction and passes the output to `on_line`,
/// line by line with line endings.
///
/// The exit status alone does not prove success: an interactive psql behind a wrapper goes on
/// after an error and exits with 0. So the script also prints marks: at the start, before the
/// commit, where any earlier error in the transaction or a change of the session makes it
/// fail, and after the commit.
pub fn run(
    script: impl FnOnce(&mut dyn Write) -> io::Result<()> + Send,
    mut on_line: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let id = unique_id();
    let marks = [
        format!("pgshell-start-{id}"),
        format!("pgshell-done-{id}"),
        format!("pgshell-committed-{id}"),
    ];
    let ([start, done, committed], id) = (&marks, &id);

    let (mut child, mut stdin, stdout) = spawn()?;

    // Writing happens in a separate thread to avoid a deadlock when both pipes are full.
    let (sent, received) = thread::scope(|s| {
        let writer = s.spawn(move || {
            stdin.write_all(SETTINGS)?;
            stdin.write_all(ROLLBACK)?;
            // Outside the transaction: an SQL file may have a commit of its own.
            writeln!(stdin, "set pgshell.run = '{id}';")?;
            stdin.write_all(BEGIN)?;
            writeln!(stdin, "select '{start}';")?;
            script(&mut stdin)?;
            // Not reached if the script failed: without the commit the server rolls back.
            write!(
                stdin,
                "select '{done}' where current_setting('pgshell.run') = '{id}';\n\
                 commit;\nselect '{committed}';\n"
            )
        });
        let received = receive(BufReader::new(stdout), &marks, &mut on_line);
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
    let seen = received?;
    if !status.success() {
        // psql has already printed the error itself to stderr.
        return Err(io::Error::other(format!("psql failed ({status})")));
    }
    broken?;
    if seen != marks.len() {
        return Err(io::Error::other("psql did not confirm success"));
    }
    Ok(())
}

/// Runs `script` and returns its whole output. If it fails, the output, which may hold the
/// server's error, becomes a part of the error.
pub fn query(script: impl FnOnce(&mut dyn Write) -> io::Result<()> + Send) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    let result = run(script, |line| {
        output.extend(line);
        Ok(())
    });
    match result {
        Ok(()) => Ok(output),
        Err(e) => {
            // The first lines have the cause, the rest are its consequences.
            let head: Vec<_> = output
                .split_inclusive(|&b| b == b'\n')
                .filter(|line| !line.trim_ascii().is_empty())
                .take(5)
                .map(|line| line[..line.len().min(500)].trim_ascii_end())
                .collect();
            if head.is_empty() {
                return Err(e);
            }
            let head = head.join(&b'\n');
            let head = String::from_utf8_lossy(&head);
            Err(io::Error::new(
                e.kind(),
                format!("{e}, its output:\n{head}"),
            ))
        }
    }
}

/// Passes output lines to `on_line`, except for the marks; returns how many marks came in order.
/// Lines before the first mark are not a result: they are passed on only if it never comes.
fn receive(
    mut stdout: impl BufRead,
    marks: &[String],
    on_line: &mut impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<usize> {
    let (mut line, mut early, mut seen) = (Vec::new(), Vec::new(), 0);
    loop {
        line.clear();
        if stdout.read_until(b'\n', &mut line)? == 0 {
            if seen == 0 && !early.is_empty() {
                on_line(&early)?;
            }
            return Ok(seen);
        }
        match marks.get(seen) {
            Some(mark) if line.trim_ascii() == mark.as_bytes() => seen += 1,
            _ if seen == 0 => early.extend(&line),
            _ => on_line(&line)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_line_is_rejected() {
        let mut lines = vec![b'a'; LINE - 1];
        lines.extend(b"\nb");
        let mut input = &lines[..];
        assert_eq!(read_line(&mut input).unwrap().len(), LINE);
        assert_eq!(read_line(&mut input).unwrap(), b"b");
        assert!(read_line(&mut input).unwrap().is_empty());
        // Endless, so this also shows that the reading stops.
        assert!(read_line(&mut BufReader::new(io::repeat(b'a'))).is_err());
    }
}
