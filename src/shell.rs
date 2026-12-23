//! `pgshell run` without a command: a prompt whose commands all go through one psql.

use std::ffi::OsStr;
use std::io::{self, BufRead, IsTerminal, Write};
use std::num::NonZeroU32;
use std::os::unix::ffi::OsStrExt;

use crate::commands::{decode_chunk, function, quote};
use crate::psql::{self, Session};

/// Runs each line of stdin as a command on the server. The server starts a new shell for
/// every command, so the directory, the variables and `$?` are carried over by us.
pub fn shell(chunk: NonZeroU32) -> io::Result<()> {
    let mut session = Session::open()?;
    let mut state = State {
        // The server's own directory is a bad place to start: it holds the database.
        dir: b"/".to_vec(),
        status: b"0".to_vec(),
        vars: b"/dev/null".to_vec(),
    };
    let file = execute(
        &mut session,
        &mut state,
        b"mktemp 2>/dev/null; cd 2>/dev/null",
        chunk,
    )?;
    state.vars = file.trim_ascii().to_vec();
    if state.vars.is_empty() {
        return Err(io::Error::other("cannot start a shell on the server"));
    }
    let result = prompt_loop(&mut session, &mut state, chunk);
    let remove = [b"rm -f ".to_vec(), quote(&state.vars)].concat();
    state.vars = b"/dev/null".to_vec();
    result.and_then(|()| execute(&mut session, &mut state, &remove, chunk).map(|_| ()))
}

fn prompt_loop(session: &mut Session, state: &mut State, chunk: NonZeroU32) -> io::Result<()> {
    let prompt = io::stdin().is_terminal();
    let (mut stdin, mut line) = (io::stdin().lock(), Vec::new());
    loop {
        if prompt {
            eprint!("{}$ ", String::from_utf8_lossy(&state.dir));
        }
        line.clear();
        if stdin.read_until(b'\n', &mut line)? == 0 {
            if prompt {
                eprintln!();
            }
            return Ok(());
        }
        let command = line.trim_ascii();
        if command.split(u8::is_ascii_whitespace).next() == Some(b"exit") {
            return Ok(());
        }
        if !command.is_empty() {
            let output = execute(session, state, command, chunk)?;
            let mut out = io::stdout();
            out.write_all(&output)?;
            // The prompt must begin on a line of its own.
            if prompt && output.last().is_some_and(|&b| b != b'\n') {
                out.write_all(b"\n")?;
            }
            out.flush()?;
        }
    }
}

/// What the next command takes over from the previous one.
struct State {
    dir: Vec<u8>,
    status: Vec<u8>,
    /// The server file with the variables. They stay there, as queries get into the log.
    vars: Vec<u8>,
}

/// Runs one command and returns its output. An error means that the session is over; an
/// error of the server is only printed.
fn execute(
    session: &mut Session,
    state: &mut State,
    command: &[u8],
    chunk: NonZeroU32,
) -> io::Result<Vec<u8>> {
    let id = psql::unique_id();
    let mark = format!("pgshell-state-{id}");
    let script = script(state, command, &mark);
    let take = |n: u64| {
        format!(
            "delete from pgshell_buffer where id = '{id}' and n = {n} \
             returning replace(encode(data, 'base64'), chr(10), ''), length(data); "
        )
    };
    let mut sql = function(
        "pgshell_run",
        &id,
        OsStr::from_bytes(&script),
        &format!(", {chunk}"),
    );
    // One line: some wrappers wait for a prompt after each.
    sql.pop();
    sql.extend(take(0).as_bytes());

    // shortcut: the output is held in memory to find the state at its end; stream it if
    // somebody prints gigabytes into a terminal.
    let (mut count, mut received, mut output) = (0, 0, Vec::new());
    let mut on_line = |line: &[u8]| {
        let line = line.trim_ascii();
        let mut data = Vec::new();
        if let Some(n) = std::str::from_utf8(line).ok().and_then(|s| s.parse().ok()) {
            count = n;
        } else if decode_chunk(&mut data, line).is_ok() {
            received += 1;
            output.extend(data);
        } else if !line.is_empty() {
            // An error of the server, which some wrappers put into the output.
            eprintln!("{}", String::from_utf8_lossy(line));
        }
        count
    };
    let count: u64 = session.ask(&sql, &mut on_line)?;
    // In parts, so that neither side blocks on a full pipe.
    for first in (1..count).step_by(100) {
        let sql: String = (first..count.min(first + 100)).map(take).collect();
        session.ask(sql.as_bytes(), &mut on_line)?;
    }
    if received != count {
        eprintln!("pgshell: received {received} of {count} chunks");
    }

    let end = output
        .windows(mark.len())
        .rposition(|w| w == mark.as_bytes());
    // No state if the command was killed or replaced the shell: keep the old one.
    if let Some(end) = end {
        let tail = &output[end + mark.len() + 1..];
        let mut parts = tail
            .strip_suffix(b"\n")
            .unwrap_or(tail)
            .splitn(2, |&b| b == b'\n');
        let mut part = || parts.next().unwrap_or_default().to_vec();
        (state.status, state.dir) = (part(), part());
        output.truncate(end);
    }
    Ok(output)
}

/// The command with the state restored before it and saved after it, even if the command
/// calls `exit` or has a syntax error. `set -a` exports every variable: only exported ones
/// are in the state. If the directory is gone, the command must not run in another one.
fn script(state: &State, command: &[u8], mark: &str) -> Vec<u8> {
    let vars = quote(&state.vars);
    let mut save = b"set -- $?; export -p > ".to_vec();
    save.extend(&vars);
    write!(save, r#"; printf "%s\n" {mark} "$1" "$PWD"; exit 0"#).expect("a Vec takes it all");
    // The variables come after cd, as they have the OLDPWD that `cd -` needs.
    let script = [
        b"exec 2>&1; trap ",
        &quote(&save)[..],
        b" EXIT; cd ",
        &quote(&state.dir),
        b"; set -- $?; . ",
        &vars,
        b"; [ $1 = 0 ] || { cd /; exit 1; }; set -a; set --; (exit ",
        &state.status,
        b"); eval ",
        &quote(command),
    ]
    .concat();
    // Scripts meant to be sourced often need bash.
    [
        b"exec $(command -v bash || echo sh) -c ",
        &quote(&script)[..],
    ]
    .concat()
}
