# pgshell

Stores files in a PostgreSQL table as `bytea` chunks and calls server-side
functions on them. It is a thin wrapper around `psql` with no other runtime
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
so quoting works. If it is not set, plain `psql` is used.

```sh
export PGSHELL_PSQL='psql -h localhost -U postgres mydb'
export PGSHELL_PSQL='docker exec -i pg psql -U postgres mydb'
```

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

A function is regular SQL. Its first parameter receives the whole file as
`bytea`, already assembled from the chunks:

```sql
-- head.sql
create or replace function head(data bytea, len int) returns bytea
  language sql as $$ select substr(data, 1, len) $$;
revoke execute on function head(bytea, int) from public;
```

```sh
pgshell def  head.sql                   # run the SQL file in one transaction
pgshell call files photo.jpg head 16    # select * from head(<content>, '16')
```

An argument of `-` is read from stdin and passed as `bytea`. It can be used once
per call:

```sql
-- append.sql
create or replace function append(data bytea, tail bytea) returns bytea
  language sql as $$ select data || tail $$;
```

```sh
pgshell def append.sql
pgshell call files photo.jpg append - < tail.bin
```

Results are printed the way `psql` prints them: `bytea` as `\x...`, columns
separated by `|`.

### Permissions

- PostgreSQL lets everyone execute a new function. Keep the `revoke` in the same
  file as `create function`, so that the function is never open to all.
- The calling role needs `SELECT` on the table, because the file is assembled on
  its behalf.

## Limitations

- `call` assembles the file in server memory; a `bytea` value is limited to 1 GB.
- Data sent through `-` must be under 512 MB: hex doubles its size and a query
  is limited to 1 GB. The same applies to the chunk size.
- The server must use the default `standard_conforming_strings = on` and
  `bytea_output = hex`.
- File content is part of the query text, so it can end up in the server log if
  the server logs statements.
- Small chunks are slow, because every chunk is a separate query.

## Tests

```sh
cargo test
```

The tests start a temporary PostgreSQL cluster and need `initdb`, `pg_ctl` and
`psql` in `PATH`.
