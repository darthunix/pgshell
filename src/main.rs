use std::ffi::{OsStr, OsString};
use std::io;
use std::num::NonZeroU64;
use std::path::Path;
use std::process::ExitCode;

use pgfile::Store;

const USAGE: &str = "\
pgfile init TABLE                создать таблицу
pgfile put  TABLE FILE [CHUNK]   загрузить файл чанками по CHUNK байт (по умолчанию 1048576)
pgfile get  TABLE FILE OUT       выгрузить файл, загруженный под именем FILE, в OUT
pgfile def  SQLFILE              выполнить SQL-файл с create function
pgfile call TABLE FILE FUNC [ARG...]
                                 вызвать FUNC(содержимое файла bytea, ARG...) и вывести результат;
                                 ARG, равный -, читается из stdin и передаётся как bytea

PGFILE_PSQL — команда запуска psql с аргументами (по умолчанию psql), например:
  PGFILE_PSQL='docker exec -i pg psql -U postgres mydb'";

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
        [cmd, file] if cmd == "def" => pgfile::define(Path::new(file)),
        [cmd, table, file, func, ref args @ ..] if cmd == "call" => store(table).and_then(|s| {
            s.call(
                file,
                &func.to_string_lossy(),
                args,
                io::stdin(),
                &mut io::stdout(),
            )
        }),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("pgfile: {e}");
            ExitCode::FAILURE
        }
    }
}

fn store(table: &OsStr) -> io::Result<Store> {
    Store::new(&table.to_string_lossy())
}

fn chunk(size: &OsStr) -> io::Result<NonZeroU64> {
    let size = size.to_string_lossy();
    size.parse().map_err(|_| {
        io::Error::other(format!(
            "размер чанка должен быть целым числом больше нуля: {size}"
        ))
    })
}
