//! Операции над таблицей с файлами.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::num::NonZeroU64;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::{hex, psql};

/// Таблица, в которой хранятся файлы.
pub struct Store {
    table: String,
}

impl Store {
    pub fn new(table: &str) -> io::Result<Self> {
        Ok(Self {
            table: identifier(table)?.to_owned(),
        })
    }

    /// Создаёт таблицу.
    pub fn init(&self) -> io::Result<()> {
        let table = &self.table;
        psql::run(
            |sql| {
                writeln!(
                    sql,
                    "create table {table} (name text, n int, data bytea not null, primary key (name, n));"
                )
            },
            io::read_to_string,
        )?;
        Ok(())
    }

    /// Загружает файл чанками по `chunk` байт под именем, равным переданному пути.
    pub fn put(&self, path: &Path, chunk: NonZeroU64) -> io::Result<()> {
        let file = File::open(path).map_err(|e| at(path, e))?;
        let name = literal(path.as_os_str());
        psql::run(
            |sql| {
                sql.write_all(b"begin;\n")?;
                let (mut data, mut insert) = (Vec::new(), Vec::new());
                for n in 0.. {
                    data.clear();
                    (&file)
                        .take(chunk.get())
                        .read_to_end(&mut data)
                        .map_err(|e| at(path, e))?;
                    // Пустой файл хранится как один пустой чанк.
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
                // Сюда доходим, только если файл прочитан целиком; иначе сервер откатит транзакцию.
                sql.write_all(b"commit;\n")
            },
            io::read_to_string,
        )?;
        Ok(())
    }

    /// Выгружает файл `name` в `out`. Существующий `out` не перезаписывается.
    pub fn get(&self, name: &OsStr, out: &Path) -> io::Result<()> {
        if out.symlink_metadata().is_ok() {
            return Err(io::Error::other(format!(
                "{} уже существует",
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
        // Отдельный запрос на чанк: общий результат psql собрал бы в памяти целиком.
        let received = psql::run(
            |sql| {
                (0..count)
                    .try_for_each(|n| self.select(sql, "data", name, &format!(" and n = {n};\n")))
            },
            |stdout| receive(stdout, &mut file),
        )?;
        if received != count {
            return Err(io::Error::other(format!(
                "получено чанков: {received} из {count}"
            )));
        }
        Ok(())
    }

    /// Вызывает на сервере `func(содержимое файла, args...)` и пишет результат в `out`.
    /// Аргумент `-` заменяется содержимым `input` типа bytea.
    // shortcut: сервер собирает файл в одно значение bytea, это предел 1 ГБ;
    // для больших файлов функция должна сама читать чанки из таблицы.
    pub fn call(
        &self,
        name: &OsStr,
        func: &str,
        args: &[&OsStr],
        mut input: impl Read,
        out: &mut impl Write,
    ) -> io::Result<()> {
        let func = identifier(func)?;
        let name = literal(name);
        // Без этой проверки функция получила бы null вместо отсутствующего файла.
        self.count(&name)?;
        let mut data = Vec::new();
        match args.iter().filter(|arg| **arg == "-").count() {
            0 => {}
            1 => {
                input.read_to_end(&mut data)?;
            }
            _ => return Err(io::Error::other("аргумент - можно указать только один раз")),
        }
        psql::run(
            |sql| {
                let mut query = format!("select * from {func}((").into_bytes();
                self.select(
                    &mut query,
                    "string_agg(data, '\\x'::bytea order by n)",
                    &name,
                    ")",
                )?;
                for arg in args {
                    query.extend(b", ");
                    if *arg == "-" {
                        query.push(b'\'');
                        hex::encode(&mut query, &data);
                        query.extend(b"'::bytea");
                    } else {
                        query.extend(literal(arg));
                    }
                }
                query.extend(b");\n");
                sql.write_all(&query)
            },
            |mut stdout| io::copy(&mut stdout, out),
        )?;
        out.flush()
    }

    /// Количество чанков файла; ошибка, если файла в таблице нет.
    fn count(&self, name: &[u8]) -> io::Result<u64> {
        let count = psql::run(
            |sql| {
                self.select(sql, "count(*)", name, "")?;
                sql.write_all(b";\n")
            },
            io::read_to_string,
        )?;
        match count.trim().parse() {
            Ok(0) => Err(io::Error::other("файл не найден в таблице")),
            Ok(count) => Ok(count),
            Err(_) => Err(io::Error::other(format!(
                "psql вернул не число чанков: {count}"
            ))),
        }
    }

    /// Пишет запрос к чанкам файла без завершающей точки с запятой.
    fn select(&self, sql: &mut dyn Write, what: &str, name: &[u8], tail: &str) -> io::Result<()> {
        let mut query = format!("select {what} from {} where name = ", self.table).into_bytes();
        query.extend(name);
        query.extend(tail.as_bytes());
        sql.write_all(&query)
    }
}

/// Выполняет SQL-файл (например, с `create function`) одной транзакцией.
pub fn define(path: &Path) -> io::Result<()> {
    let mut file = File::open(path).map_err(|e| at(path, e))?;
    psql::run(
        |sql| {
            sql.write_all(b"begin;\n")?;
            io::copy(&mut file, sql)?;
            // Точка с запятой на случай, если в конце файла её нет.
            sql.write_all(b"\n;\ncommit;\n")
        },
        io::read_to_string,
    )?;
    Ok(())
}

/// Декодирует чанки из вывода psql в `file`, возвращает их количество.
fn receive(stdout: impl Read, file: &mut File) -> io::Result<u64> {
    let mut lines = BufReader::new(stdout);
    let (mut line, mut data, mut rows) = (Vec::new(), Vec::new(), 0);
    loop {
        line.clear();
        if lines.read_until(b'\n', &mut line)? == 0 {
            return Ok(rows);
        }
        data.clear();
        hex::decode(&mut data, line.strip_suffix(b"\n").unwrap_or(&line))?;
        file.write_all(&data)?;
        rows += 1;
    }
}

/// Имена таблиц и функций подставляются в SQL как есть, поэтому допускаются только
/// простые идентификаторы: `name` или `schema.name`.
fn identifier(s: &str) -> io::Result<&str> {
    let simple = |s: &str| {
        !s.is_empty()
            && !s.starts_with(|c: char| c.is_ascii_digit())
            && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    if s.split('.').count() > 2 || !s.split('.').all(simple) {
        return Err(io::Error::other(format!("недопустимое имя: {s}")));
    }
    Ok(s)
}

/// Строковый литерал SQL.
// shortcut: рассчитан на standard_conforming_strings = on (значение по умолчанию),
// для серверов с off понадобятся литералы E'...'.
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
