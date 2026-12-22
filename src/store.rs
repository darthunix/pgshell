//! Operations on the table that holds the files.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::num::NonZeroU64;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::{hex, psql};

/// A table that stores files.
pub struct Store {
    table: String,
}

impl Store {
    pub fn new(table: &str) -> io::Result<Self> {
        Ok(Self {
            table: identifier(table)?.to_owned(),
        })
    }

    /// Creates the table.
    pub fn init(&self) -> io::Result<()> {
        let table = &self.table;
        psql::query(|sql| {
            writeln!(
                sql,
                "create table {table} (name text, n int, data bytea not null, primary key (name, n));"
            )
        })?;
        Ok(())
    }

    /// Uploads a file in chunks of `chunk` bytes; the given path becomes its name.
    pub fn put(&self, path: &Path, chunk: NonZeroU64) -> io::Result<()> {
        let file = File::open(path).map_err(|e| at(path, e))?;
        let name = literal(path.as_os_str());
        psql::query(|sql| {
            let (mut data, mut insert) = (Vec::new(), Vec::new());
            for n in 0.. {
                data.clear();
                (&file)
                    .take(chunk.get())
                    .read_to_end(&mut data)
                    .map_err(|e| at(path, e))?;
                // An empty file is stored as a single empty chunk.
                if data.is_empty() && n > 0 {
                    break;
                }
                insert.clear();
                write!(
                    insert,
                    "insert into {} (name, n, data) values (",
                    self.table
                )?;
                insert.extend(&name);
                write!(insert, ", {n}, '")?;
                hex::encode(&mut insert, &data);
                insert.extend(b"');\n");
                sql.write_all(&insert)?;
            }
            Ok(())
        })?;
        Ok(())
    }

    /// Downloads the file `name` to `out`. An existing `out` is not overwritten.
    pub fn get(&self, name: &OsStr, out: &Path) -> io::Result<()> {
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
        self.fetch(&literal(name), file)
            .and_then(|()| fs::rename(part, out))
            .map_err(|e| {
                let _ = fs::remove_file(part);
                at(out, e)
            })
    }

    fn fetch(&self, name: &[u8], mut file: File) -> io::Result<()> {
        let count = self.count(name)?;
        let (mut data, mut received) = (Vec::new(), 0);
        // One query per chunk: psql would buffer a combined result in memory.
        // The length after the data reveals output cut short on the way.
        psql::run(
            |sql| {
                (0..count).try_for_each(|n| {
                    self.select(sql, "data, length(data)", name, &format!(" and n = {n};\n"))
                })
            },
            |line| {
                let line = line.trim_ascii();
                if line.is_empty() {
                    return Ok(());
                }
                data.clear();
                decode_chunk(&mut data, line)?;
                received += 1;
                file.write_all(&data)
            },
        )?;
        if received != count {
            return Err(io::Error::other(format!(
                "received {received} of {count} chunks"
            )));
        }
        Ok(())
    }

    /// SQL expression for the whole content of the file `name` as one bytea value.
    // shortcut: the server assembles the file into one bytea value, limited to 1 GB;
    // for larger files the function should take a file name and read the chunks itself.
    fn content(&self, name: &OsStr) -> io::Result<Vec<u8>> {
        let name = literal(name);
        // Without this check the function would get null for a missing file.
        self.count(&name)?;
        let mut sql = vec![b'('];
        self.select(
            &mut sql,
            "string_agg(data, '\\x'::bytea order by n)",
            &name,
            ")",
        )?;
        Ok(sql)
    }

    /// Number of chunks in the file; an error if the file is not in the table.
    fn count(&self, name: &[u8]) -> io::Result<u64> {
        let count = psql::query(|sql| {
            self.select(sql, "count(*)", name, "")?;
            sql.write_all(b";\n")
        })?;
        let count = String::from_utf8_lossy(&count);
        match count.trim().parse() {
            Ok(0) => Err(io::Error::other("file not found in the table")),
            Ok(count) => Ok(count),
            Err(_) => Err(io::Error::other(format!(
                "psql returned an invalid chunk count: {count}"
            ))),
        }
    }

    /// Writes a query over the file's chunks without the trailing semicolon.
    fn select(&self, sql: &mut dyn Write, what: &str, name: &[u8], tail: &str) -> io::Result<()> {
        let mut query = format!("select {what} from {} where name = ", self.table).into_bytes();
        query.extend(name);
        query.extend(tail.as_bytes());
        sql.write_all(&query)
    }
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

/// Calls the server-side function `func(args...)` and writes the result to `out`.
///
/// `-` stands for the content of `input` and `@TABLE:FILE` for a stored file, both as bytea.
/// `@@` at the start escapes a literal `@`.
///
/// A single `bytea` result, which psql prints as `\x`-hex, is written out as its raw bytes;
/// any other result (text, a number, several columns) is not valid `\x`-hex and is written
/// verbatim. So `run` and `download` read as text or rebuild a file without a flag.
pub fn call(
    func: &str,
    args: &[&OsStr],
    mut input: impl Read,
    out: &mut impl Write,
) -> io::Result<()> {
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
                input.read_to_end(&mut data)?;
                query.push(b'\'');
                hex::encode(&mut query, &data);
                query.extend(b"'::bytea");
            }
            [b'@', rest @ ..] if rest.starts_with(b"@") => {
                query.extend(literal(OsStr::from_bytes(rest)));
            }
            [b'@', rest @ ..] => {
                let colon = rest.iter().position(|&b| b == b':').ok_or_else(|| {
                    let arg = arg.display();
                    io::Error::other(format!(
                        "{arg}: expected @TABLE:FILE (use @@ for a literal @)"
                    ))
                })?;
                let table = String::from_utf8_lossy(&rest[..colon]);
                let content = Store::new(&table)
                    .and_then(|s| s.content(OsStr::from_bytes(&rest[colon + 1..])))
                    .map_err(|e| at(Path::new(arg), e))?;
                query.extend(content);
            }
            _ => query.extend(literal(arg)),
        }
    }
    query.extend(b");\n");
    let output = psql::query(|sql| sql.write_all(&query))?;
    let mut bytes = Vec::new();
    if hex::decode(&mut bytes, output.trim_ascii()).is_ok() {
        out.write_all(&bytes)?;
    } else {
        out.write_all(&output)?;
    }
    out.flush()
}

/// Decodes an output line `\x<hex>|<length>` and appends the bytes to `out`.
fn decode_chunk(out: &mut Vec<u8>, line: &[u8]) -> io::Result<()> {
    let bad = || {
        let line = String::from_utf8_lossy(&line[..line.len().min(200)]);
        io::Error::other(format!(
            "expected a chunk of the file, psql returned: {line}"
        ))
    };
    let bar = line.iter().position(|&b| b == b'|').ok_or_else(bad)?;
    hex::decode(out, &line[..bar]).map_err(|_| bad())?;
    if line[bar + 1..] != *out.len().to_string().as_bytes() {
        return Err(bad());
    }
    Ok(())
}

/// Table and function names are inserted into SQL verbatim, so only simple
/// identifiers are allowed: `name` or `schema.name`.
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

/// An SQL string literal.
// shortcut: assumes standard_conforming_strings = on (the default),
// servers with it off would need E'...' literals.
fn literal(s: &OsStr) -> Vec<u8> {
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

fn at(path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_chunk_is_rejected() {
        let mut data = Vec::new();
        decode_chunk(&mut data, b"\\x0102|2").unwrap();
        assert_eq!(data, [1, 2]);
        decode_chunk(&mut Vec::new(), b"\\x|0").unwrap();
        for line in [&b"\\x01"[..], b"\\x01|2", b"\\x0102|", b"ERROR:  oops"] {
            assert!(decode_chunk(&mut Vec::new(), line).is_err());
        }
    }
}
