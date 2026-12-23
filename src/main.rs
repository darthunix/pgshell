//! Moves files to and from a PostgreSQL server and runs programs there, using only psql.

mod base64;
mod commands;
mod hex;
mod psql;
mod shell;
mod stream;

use std::ffi::{OsStr, OsString};
use std::io;
use std::num::NonZeroU32;
use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "\
pgshell init                    install the server side; repeat after an update of pgshell
pgshell upload   LOCAL REMOTE   copy a local file to the server, overwriting REMOTE
pgshell download REMOTE LOCAL   copy a file from the server
pgshell run      COMMAND [-]    run a shell command on the server, print its output and
                                return its exit code; with - it gets stdin
pgshell run                     run commands from a prompt over one connection; there,
                                edit FILE opens a server file in the local editor,
                                upload and download work as above
pgshell stream   COMMAND        run a shell command on the server and pass its input, output
                                and standard error on while it runs; return its exit code
pgshell def      SQLFILE        run an SQL file, e.g. with create function
pgshell call     FUNC [ARG...]  call an SQL function and print its result; a single bytea
                                result is written as its raw bytes, the ARG - is stdin
                                as bytea

PGSHELL_PSQL is the psql command with its arguments (default: psql -X), for example:
  PGSHELL_PSQL='docker exec -i pg psql -X -U postgres mydb'
PGSHELL_CHUNK is the number of bytes sent or received per query (default: 48000)";

// Base64 makes 64000 characters of this, and some channels drop a query longer than 64 KiB.
pub const DEFAULT_CHUNK: NonZeroU32 = NonZeroU32::new(48_000).unwrap();

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let args: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
    let mut code = ExitCode::SUCCESS;
    let mut run = |command, input| {
        code = chunk()
            .and_then(|c| commands::run(command, input, c))?
            .into();
        Ok(())
    };
    let result = match args[..] {
        [cmd] if cmd == "init" => commands::init(),
        [cmd, local, remote] if cmd == "upload" => {
            chunk().and_then(|c| commands::upload(Path::new(local), remote, c))
        }
        [cmd, remote, local] if cmd == "download" => {
            chunk().and_then(|c| commands::download(remote, Path::new(local), c))
        }
        [cmd] if cmd == "run" => chunk().and_then(shell::shell),
        [cmd, command] if cmd == "run" => run(command, false),
        [cmd, command, input] if cmd == "run" && input == "-" => run(command, true),
        [cmd, command] if cmd == "stream" => chunk()
            .and_then(|c| stream::stream(command, c))
            .map(|status| code = status.into()),
        [cmd, file] if cmd == "def" => commands::define(Path::new(file)),
        [cmd, func, ref args @ ..] if cmd == "call" => {
            commands::call(&func.to_string_lossy(), args)
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => code,
        Err(e) => {
            eprintln!("pgshell: {e}");
            ExitCode::FAILURE
        }
    }
}

fn chunk() -> io::Result<NonZeroU32> {
    let Some(size) = std::env::var_os("PGSHELL_CHUNK") else {
        return Ok(DEFAULT_CHUNK);
    };
    let size = size.to_string_lossy();
    size.parse()
        .map_err(|_| io::Error::other(format!("PGSHELL_CHUNK must be a positive integer: {size}")))
}
