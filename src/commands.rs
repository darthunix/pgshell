//! The commands. Files travel through the table pgshell_buffer, see script/tools.sql.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::num::NonZeroU32;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::{base64, hex, psql};

/// Installs the buffer table and the server-side functions, or updates the functions.
pub fn init() -> io::Result<()> {
    // On one line: a wrapper may wait for an answer to each, and with hundreds of them the
    // server would end the transaction as idle.
    let mut script =
        b"\\set SHOW_CONTEXT never\ndo $$ begin execute convert_from(decode('".to_vec();
    base64::encode(&mut script, include_bytes!("../script/tools.sql"));
    // The error of the server would hold the whole script.
    script.extend(
        b"', 'base64'), 'UTF8'); exception when others then \
          raise exception using errcode = sqlstate, message = sqlerrm; end $$;\n",
    );
    psql::query(|sql| sql.write_all(&script))?;
    Ok(())
}

/// Copies the local file `path` to the server file `remote`, which is overwritten.
pub fn upload(path: &Path, remote: &OsStr, chunk: NonZeroU32) -> io::Result<()> {
    let file = File::open(path).map_err(|e| at(path, e))?;
    let id = psql::unique_id();
    let mut sent = 0;
    let written = psql::query(|sql| {
        sent = send(sql, &id, file, path, chunk)?;
        sql.write_all(&function("pgshell_write", &id, remote, ""))
    })?;
    let written = String::from_utf8_lossy(&written);
    if written.trim() != sent.to_string() {
        return Err(io::Error::other(format!(
            "sent {sent} bytes, the server wrote: {}",
            written.trim()
        )));
    }
    Ok(())
}

/// Copies the server file `remote` to `out`. An existing `out` is not overwritten.
pub fn download(remote: &OsStr, out: &Path, chunk: NonZeroU32) -> io::Result<()> {
    if out.symlink_metadata().is_ok() {
        return Err(io::Error::other(format!(
            "{} already exists",
            out.display()
        )));
    }
    let mut part = out.as_os_str().to_owned();
    part.push(".part");
    let part = Path::new(&part);
    let file = File::create_new(part).map_err(|e| at(part, e))?;
    let id = psql::unique_id();
    let read = function("pgshell_read", &id, remote, &format!(", {chunk}"));
    fetch(&id, file, |sql| sql.write_all(&read))
        .and_then(|()| fs::rename(part, out))
        .map_err(|e| {
            let _ = fs::remove_file(part);
            at(out, e)
        })
}

/// Runs a shell command on the server, passes on its output and standard error and returns
/// its exit code. With `input`, the command gets our stdin.
pub fn run(command: &OsStr, input: bool, chunk: NonZeroU32) -> io::Result<u8> {
    // The status and the errors travel before the output: a failed SQL call would bring the
    // text of our function instead of them. With eval, a syntax error is an error of the
    // command alone.
    let script = [
        b"e=$(mktemp) && o=$(mktemp) || exit\n( eval ",
        &quote(command.as_bytes())[..],
        b" ) > \"$o\" 2> \"$e\"; st=$?\n\
        echo $st $(wc -c < \"$e\") && cat \"$e\" \"$o\"; st=$?; rm -f \"$e\" \"$o\"; exit $st",
    ]
    .concat();
    let id = psql::unique_id();
    let mut result = RunResult::default();
    fetch(&id, &mut result, |sql| {
        if input {
            send(sql, &id, io::stdin(), Path::new("stdin"), chunk)?;
        }
        sql.write_all(&function(
            "pgshell_run",
            &id,
            OsStr::from_bytes(&script),
            &format!(", {chunk}"),
        ))
    })?;
    match result.status {
        Some(status) => Ok(status),
        None => Err(io::Error::other("the server did not return an exit code")),
    }
}

/// Takes the output of the script above, `<status> <length of errors>\n<errors><output>`,
/// apart.
#[derive(Default)]
struct RunResult {
    head: Vec<u8>,
    status: Option<u8>,
    errors: usize,
}

impl Write for RunResult {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.status.is_none() {
            // Byte by byte: a chunk may end inside the first line.
            if data.first() != Some(&b'\n') {
                self.head.extend(data.first());
                return Ok(data.len().min(1));
            }
            let head = String::from_utf8_lossy(&self.head);
            let bad = || io::Error::other(format!("invalid result of a command: {head}"));
            let (status, errors) = head.split_once(' ').ok_or_else(bad)?;
            self.errors = errors.trim().parse().map_err(|_| bad())?;
            self.status = Some(status.parse().map_err(|_| bad())?);
            return Ok(1);
        }
        if self.errors > 0 {
            let part = &data[..data.len().min(self.errors)];
            io::stderr().write_all(part)?;
            self.errors -= part.len();
            return Ok(part.len());
        }
        io::stdout().write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stdout().flush()
    }
}

/// A call of one of our functions that work on the buffer.
pub fn function(func: &str, id: &str, arg: &OsStr, tail: &str) -> Vec<u8> {
    let mut sql = format!("select {func}('{id}', ").into_bytes();
    sql.extend(literal(arg));
    sql.extend(format!("{tail}) where {};\n", psql::SAME_SESSION).as_bytes());
    sql
}

/// Writes inserts that put `input` into the buffer and returns its size; `name` is for
/// error messages.
pub fn send(
    sql: &mut dyn Write,
    id: &str,
    mut input: impl Read,
    name: &Path,
    chunk: NonZeroU32,
) -> io::Result<usize> {
    let (mut data, mut insert, mut size) = (Vec::new(), Vec::new(), 0);
    for n in 0.. {
        data.clear();
        (&mut input)
            .take(chunk.get().into())
            .read_to_end(&mut data)
            .map_err(|e| at(name, e))?;
        if data.is_empty() {
            break;
        }
        size += data.len();
        insert.clear();
        write!(
            insert,
            "insert into pgshell_buffer select '{id}', {n}, decode('"
        )?;
        base64::encode(&mut insert, &data);
        writeln!(insert, "', 'base64') where {};", psql::SAME_SESSION)?;
        sql.write_all(&insert)?;
    }
    Ok(size)
}

/// Runs `fill`, which puts data into the buffer and returns the number of chunks, then
/// moves them to `out`. The number must be known before the queries for the chunks are
/// written, and a wrapper may read all its input before it answers. So the first session
/// returns only the first chunk, and the rest, if any, need another one.
fn fetch(
    id: &str,
    mut out: impl Write,
    fill: impl FnOnce(&mut dyn Write) -> io::Result<()> + Send,
) -> io::Result<()> {
    // One query per chunk: psql would buffer a combined result in memory.
    // The length after the data reveals output cut short on the way.
    // The server breaks base64 into lines, but a chunk must stay on one.
    let select = format!(
        "select replace(encode(data, 'base64'), chr(10), ''), length(data) \
         from pgshell_buffer where id = '{id}' and n ="
    );
    let delete = format!("delete from pgshell_buffer where id = '{id}'");
    let output = psql::query(|sql| {
        fill(sql)?;
        writeln!(sql, "{select} 0;")?;
        // More chunks stay for the second session.
        writeln!(
            sql,
            "{delete} and not exists (select 1 from pgshell_buffer where id = '{id}' and n = 1);"
        )
    })?;
    let mut lines = output.trim_ascii().split(|&b| b == b'\n');
    let count = String::from_utf8_lossy(lines.next().unwrap_or_default());
    let count: u64 = count
        .trim()
        .parse()
        .map_err(|_| io::Error::other(format!("psql returned an invalid chunk count: {count}")))?;

    let (mut data, mut received) = (Vec::new(), 0);
    let mut receive = |line: &[u8]| {
        let line = line.trim_ascii();
        if line.is_empty() {
            return Ok(());
        }
        data.clear();
        decode_chunk(&mut data, line)?;
        received += 1;
        out.write_all(&data)
    };
    let mut result = lines.try_for_each(&mut receive);
    if count > 1 {
        result = result.and_then(|()| {
            psql::run(
                |sql| {
                    (1..count).try_for_each(|n| writeln!(sql, "{select} {n};"))?;
                    writeln!(sql, "{delete};")
                },
                &mut receive,
            )
        });
        if result.is_err() {
            // The first session has committed the chunks, so they would stay in the table.
            let _ = psql::query(|sql| writeln!(sql, "{delete};"));
        }
    }
    result?;
    if received != count {
        return Err(io::Error::other(format!(
            "received {received} of {count} chunks"
        )));
    }
    out.flush()
}

/// Runs an SQL file (e.g. with `create function`) in a single transaction.
pub fn define(path: &Path) -> io::Result<()> {
    let mut file = File::open(path).map_err(|e| at(path, e))?;
    psql::query(|sql| {
        io::copy(&mut file, sql)?;
        // The semicolon covers files that do not end with one.
        sql.write_all(b"\n;\n")
    })?;
    Ok(())
}

/// Calls the server-side function `func(args...)` and writes the result to stdout.
///
/// The argument `-` stands for the content of stdin as bytea.
///
/// A single `bytea` result, which psql prints as `\x`-hex, is written out as its raw bytes;
/// any other result (text, a number, several columns) is not valid `\x`-hex and is written
/// verbatim. So a program's output reads as text and a file is rebuilt without a flag.
pub fn call(func: &str, args: &[&OsStr]) -> io::Result<()> {
    if args.iter().filter(|arg| **arg == "-").count() > 1 {
        return Err(io::Error::other("argument - can be given only once"));
    }
    let mut query = format!("select * from {}(", identifier(func)?).into_bytes();
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            query.extend(b", ");
        }
        match arg.as_bytes() {
            b"-" => {
                let mut data = Vec::new();
                io::stdin().read_to_end(&mut data)?;
                query.extend(b"decode('");
                base64::encode(&mut query, &data);
                query.extend(b"', 'base64')");
            }
            _ => query.extend(literal(arg)),
        }
    }
    query.extend(b");\n");
    let output = psql::query(|sql| sql.write_all(&query))?;
    let (mut bytes, mut out) = (Vec::new(), io::stdout());
    if hex::decode(&mut bytes, output.trim_ascii()).is_ok() {
        out.write_all(&bytes)?;
    } else {
        out.write_all(&output)?;
    }
    out.flush()
}

/// Decodes an output line `<base64>|<length>` and appends the bytes to `out`.
pub fn decode_chunk(out: &mut Vec<u8>, line: &[u8]) -> io::Result<()> {
    let bad = || {
        let line = String::from_utf8_lossy(&line[..line.len().min(200)]);
        io::Error::other(format!(
            "expected a chunk of the file, psql returned: {line}"
        ))
    };
    let bar = line.iter().position(|&b| b == b'|').ok_or_else(bad)?;
    base64::decode(out, &line[..bar]).map_err(|_| bad())?;
    if line[bar + 1..] != *out.len().to_string().as_bytes() {
        return Err(bad());
    }
    Ok(())
}

/// A function name is inserted into SQL verbatim, so only simple identifiers
/// are allowed: `name` or `schema.name`.
fn identifier(s: &str) -> io::Result<&str> {
    let simple = |s: &str| {
        !s.is_empty()
            && !s.starts_with(|c: char| c.is_ascii_digit())
            && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    if s.split('.').count() > 2 || !s.split('.').all(simple) {
        return Err(io::Error::other(format!("invalid name: {s}")));
    }
    Ok(s)
}

/// An SQL string literal; relies on standard_conforming_strings, which psql::run turns on.
pub fn literal(s: &OsStr) -> Vec<u8> {
    let mut out = vec![b'\''];
    for &b in s.as_bytes() {
        if b == b'\'' {
            out.push(b'\'');
        }
        out.push(b);
    }
    out.push(b'\'');
    out
}

/// One word for the shell on the server.
pub fn quote(s: &[u8]) -> Vec<u8> {
    let mut out = vec![b'\''];
    for &b in s {
        match b {
            b'\'' => out.extend(b"'\\''"),
            _ => out.push(b),
        }
    }
    out.push(b'\'');
    out
}

pub fn at(path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_chunk_is_rejected() {
        let mut data = Vec::new();
        decode_chunk(&mut data, b"AQI=|2").unwrap();
        assert_eq!(data, [1, 2]);
        decode_chunk(&mut Vec::new(), b"|0").unwrap();
        for line in [&b"AQ=="[..], b"AQ==|2", b"AQI=|", b"ERROR:  oops"] {
            assert!(decode_chunk(&mut Vec::new(), line).is_err());
        }
    }
}
