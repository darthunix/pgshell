# pgshell

Stores files in a PostgreSQL table as `bytea` chunks and calls SQL functions, on
those files or on any other arguments. It is a thin wrapper around `psql` with no other runtime
dependencies.

`init`, `put` and `get` use only plain `INSERT` and `SELECT`: no `COPY`, no
cursors.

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

## Files

```sh
pgshell init files                      # create the table
pgshell put  files photo.jpg 65536      # upload in 64 KiB chunks (default 1 MiB)
pgshell get  files photo.jpg copy.jpg   # download
```

- The path passed to `put` becomes the file name: `a/x` and `./a/x` are
  different files.
- Nothing is overwritten: `put` fails if the name is already stored, `get` fails
  if the output file exists.
- `put` runs in one transaction, so a failed upload leaves nothing behind.
- `get` writes to `OUT.part` and renames it on success. After an interrupted
  `get`, remove the leftover `OUT.part` by hand.

The table is ordinary, so list and delete files with SQL:

```sql
select name, count(*) as chunks, sum(length(data)) as bytes from files group by name;
delete from files where name = 'photo.jpg';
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

Arguments are passed in order:

| Argument      | What the function gets                          |
|---------------|-------------------------------------------------|
| `16`, `hello` | a plain value, the server picks its type        |
| `@TABLE:FILE` | a stored file as `bytea`, assembled from chunks |
| `-`           | stdin as `bytea`, at most once per call         |
| `@@user`      | the plain value `@user`                         |

`script/tools.sql` ships three such functions that move data between the
database and the server with `COPY ... FROM/TO PROGRAM`, which runs on the
server and so works even where COPY to the client does not:

```sh
pgshell def script/tools.sql

# a stored file (assembled from its chunks) to a file on the server
pgshell call upload /srv/photo.jpg @files:photo.jpg

# a local file straight to the server, without storing it first
cat report.pdf | pgshell call upload /srv/report.pdf -

# a server file back out, rebuilt byte for byte
pgshell call download /srv/photo.jpg > photo.jpg

# run a program on the server, feeding it a stored file as stdin
pgshell call run 'tar tz' @files:archive.tgz
```

`run` and `download` return `bytea`. `call` writes a single `bytea` result as
its raw bytes (a program's output reads as text, a file comes back whole); any
other result prints as text. In SQL you can wrap the result yourself:

```sql
select convert_from(run('uname -a'), 'UTF8');
select upload('/srv/photo.jpg.gz', run('gzip -9', download('/srv/photo.jpg')));
```

They need `perl` and the `pg_execute_server_program` role on the server; read the
header of `script/tools.sql` before granting it.

For files too large to assemble in memory, take the file name as a plain value
and read the chunks inside the function:

```sql
-- file_size.sql
create or replace function file_size(file text) returns bigint
  language plpgsql as $$
declare
  chunk bytea;
  total bigint := 0;
begin
  for chunk in select data from files where name = file order by n loop
    total := total + length(chunk);
  end loop;
  return total;
end $$;
```

```sh
pgshell def  file_size.sql
pgshell call file_size photo.jpg
```

Apart from a single `bytea`, results are printed the way `psql` prints them: columns
separated by `|`, and `bytea` among several columns or rows as `\x...`. A text result
that itself looks like `\x41` is taken for `bytea` and decoded too.

### Permissions

- PostgreSQL lets everyone execute a new function. Keep the `revoke` in the same
  file as `create function`, so that the function is never open to all.
- With `@TABLE:FILE` the calling role needs `SELECT` on the table, because the
  file is assembled on its behalf.
- The `script/tools.sql` functions run `COPY ... PROGRAM`, so the calling role
  needs the `pg_execute_server_program` role (grant it only to trusted roles).

## Limitations

- `@TABLE:FILE` assembles the file in server memory; a `bytea` value is limited
  to 1 GB.
- `call` works with functions, not procedures, and cannot pass `null` or
  a plain `-`.
- Data sent through `-` must be under 512 MB: hex doubles its size and a query
  is limited to 1 GB. The same applies to the chunk size.
- File content is part of the query text, so it can end up in the server log if
  the server logs statements.
- Small chunks are slow, because every chunk is a separate query.
- `upload`, `download` and `run` (in `script/tools.sql`) pass the whole content
  through memory and need `perl` on the server; `run` sends the program's
  standard error to the server log, not to the caller.

## Tests

```sh
cargo test
```

The tests start a temporary PostgreSQL cluster and need `initdb`, `pg_ctl` and
`psql` in `PATH`.
