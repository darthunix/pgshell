# pgshell

Copies files to and from a PostgreSQL server, runs programs there and calls SQL functions,
all through `psql`. It is a thin wrapper around it with no other runtime dependencies.

Data travels in chunks through a table with plain `INSERT` and `SELECT`: the client uses no
`COPY` and no cursors, so any channel that carries psql input and output will do. On the
server, `COPY ... FROM/TO PROGRAM` moves it between the table and files or programs.

## Build

```sh
cargo build --release    # target/release/pgshell
```

Unix only. `psql` is needed at run time.

## Connection

`PGSHELL_PSQL` holds the `psql` command with its arguments. It is parsed by `sh`,
so quoting works, and run exactly as given. If it is not set, `psql -X` is used;
keep `-X` in your own command so that `~/.psqlrc` cannot change the output.

```sh
export PGSHELL_PSQL='psql -X -h localhost -U postgres mydb'
export PGSHELL_PSQL='docker exec -i pg psql -X -U postgres mydb'
```

Any program that reads psql input from stdin and prints psql output to stdout will
do. Its exit code is not trusted alone: `pgshell` also checks that every statement
succeeded and the transaction was committed.

## Setup

```sh
pgshell init
```

creates the table `pgshell_buffer` and the server-side functions
([`script/tools.sql`](script/tools.sql)) in the current schema. Run it once per database and
again after every update of `pgshell`.

The server needs `perl`. The calling role needs:

- to be a superuser or a member of `pg_execute_server_program`. This lets it run any program
  as the server's OS user, so grant it only to roles you trust;
- `select, insert, delete` on `pgshell_buffer`, if another role ran `init`. A role with
  `select` on it can see the data of others while it is in transit.

## Files and programs

```sh
pgshell upload   photo.jpg /srv/photo.jpg    # to the server
pgshell download /srv/photo.jpg copy.jpg     # from the server
pgshell run      'ls -l /srv'                # run a shell command there
pgshell run      'tar tz' - < archive.tgz    # - passes stdin to it
```

- Paths on the server are best absolute: others are relative to its data directory.
- `upload` overwrites the file on the server, but only touches it once all the data has
  arrived. `download` fails if the local file exists.
- `download` writes to `LOCAL.part` and renames it on success. After an interrupted
  `download`, remove the leftover `LOCAL.part` by hand.
- `run` prints the output after the command has finished, and fails if it exits non-zero. Its
  standard error goes to the server log; add `2>&1` to see it.

`PGSHELL_CHUNK` sets the number of bytes sent or received per query, 48000 by default.
In a query and its output the data is in base64 and takes a third more space, so by default a
query fits into 64 KiB, a limit some channels have. Without such a limit, larger chunks are faster.

An interrupted `download` or `run` may leave its data in the buffer. When no transfer is in
progress, clean it with:

```sql
truncate pgshell_buffer;
```

## Functions

`def` runs an SQL file in one transaction, `call` calls any SQL function:

```sql
-- add.sql
create or replace function add(a int, b int) returns int
  language sql as $$ select a + b $$;
```

```sh
pgshell def  add.sql
pgshell call add 2 3
```

Arguments are passed in order as plain values, and the server picks their types. The argument
`-` stands for stdin as `bytea` and can be given once per call.

A single `bytea` result is written as its raw bytes. Other results are printed the way `psql`
prints them: columns separated by `|`, and `bytea` among several columns or rows as `\x...`.
A text result that itself looks like `\x41` is taken for `bytea` and decoded too.

PostgreSQL lets everyone execute a new function. To restrict it, keep the `revoke` in the same
file as `create function`, so that the function is never open to all.

`init` also installs `upload(path, data)`, `download(path)` and `run(command, input)` for use
in SQL. They work on whole `bytea` values:

```sql
select convert_from(run('uname -a'), 'UTF8');
select upload('/srv/photo.jpg.gz', run('gzip -9', download('/srv/photo.jpg')));
```

## Limitations

- `call` works with functions, not procedures, and cannot pass `null` or a plain `-`.
- The result of `call`, the chunk size and the data of the SQL functions `upload`, `download`
  and `run` must be under 512 MB: they are held in memory in hex, which doubles their size,
  and a value is limited to 1 GB. Data sent through `call` with `-` is in base64, so its own
  limit is about 750 MB. The commands `upload`, `download` and `run` have no such limits.
- The server writes a file, or runs a command, in a single query, which must fit into
  `statement_timeout`.
- Data is part of the query text, so it can end up in the server log if the server logs
  statements.
- If a command given to `run` with `-` has a syntax error, a copy of its input stays among the
  server's temporary files.

## Upgrading from put and get

Earlier versions stored files in tables with `put` and `get`. This version does not read
them: fetch the files with the old version first, or write them to the server's disk after
`pgshell init`:

```sql
select upload('/srv/photo.jpg', string_agg(data, '' order by n))
from files where name = 'photo.jpg';
```

## Tests

```sh
cargo test
```

The tests start a temporary PostgreSQL cluster and need `initdb`, `pg_ctl` and
`psql` in `PATH`, and `perl`.

## License

[BSD 2-Clause](LICENSE)
