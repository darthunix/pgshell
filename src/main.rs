//! Stores files in a table as bytea chunks, using psql and plain INSERT/SELECT.

mod hex;
mod psql;
mod store;

use std::ffi::{OsStr, OsString};
use std::io;
use std::num::NonZeroU64;
use std::path::Path;
use std::process::ExitCode;

use store::Store;

const USAGE: &str = "\
pgshell init TABLE                create the table
pgshell put  TABLE FILE [CHUNK]   upload a file in chunks of CHUNK bytes (default 1048576)
pgshell get  TABLE FILE OUT       download the file stored under the name FILE to OUT
pgshell def  SQLFILE              run an SQL file with create function
pgshell call FUNC [ARG...]        call an SQL function and print its result; a single bytea
                                  result is written as its raw bytes. ARG is one of:
                                    -            stdin as bytea
                                    @TABLE:FILE  stored file as bytea
                                    VALUE        plain value (@@ for a leading @)

PGSHELL_PSQL is the psql command with its arguments (default: psql -X), for example:
  PGSHELL_PSQL='docker exec -i pg psql -X -U postgres mydb'";

const DEFAULT_CHUNK: NonZeroU64 = NonZeroU64::new(1 << 20).unwrap();

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let args: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
    let result = match args[..] {
        [cmd, table] if cmd == "init" => store(table).and_then(|s| s.init()),
        [cmd, table, file] if cmd == "put" => {
            store(table).and_then(|s| s.put(Path::new(file), DEFAULT_CHUNK))
        }
        [cmd, table, file, size] if cmd == "put" => {
            store(table).and_then(|s| s.put(Path::new(file), chunk(size)?))
        }
        [cmd, table, file, out] if cmd == "get" => {
            store(table).and_then(|s| s.get(file, Path::new(out)))
        }
        [cmd, file] if cmd == "def" => store::define(Path::new(file)),
        [cmd, func, ref args @ ..] if cmd == "call" => store::call(&func.to_string_lossy(), args),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("pgshell: {e}");
            ExitCode::FAILURE
        }
    }
}

fn store(table: &OsStr) -> io::Result<Store> {
    Store::new(&table.to_string_lossy())
}

fn chunk(size: &OsStr) -> io::Result<NonZeroU64> {
    let size = size.to_string_lossy();
    size.parse()
        .map_err(|_| io::Error::other(format!("chunk size must be a positive integer: {size}")))
}
