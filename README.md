# pgshell

Copies files to and from a PostgreSQL server, runs programs there and calls SQL functions,
all through `psql`. It is a thin wrapper around it with no other runtime dependencies.

It is for administrators who have `psql` and a superuser role in the cluster, but no SSH access
to the server. PostgreSQL already lets such a role run programs as the OS user of the server
(usually `postgres`); `pgshell` turns that into a handy shell: run a command, put a file on the
server, take one back. It gives no rights that the role does not already have.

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

The server needs `perl` with the modules that come with it. The calling role needs:

- to be a superuser or a member of `pg_execute_server_program`. This lets it run any program
  as the server's OS user, so grant it only to roles you trust;
- `select, insert, delete` on `pgshell_buffer`, if another role ran `init`. A role with
  `select` on it can see the data of others while it is in transit.

## Running commands

### stream

`pgshell stream COMMAND` runs a command on the server and passes its input and output on while
it runs. With `bash` as the command you get a shell on the server, and from there `ssh` takes
you to other hosts:

```
$ pgshell stream 'bash --noediting -i 2>&1'
pgshell: the command has started, Ctrl+D ends its input
postgres@db:~/data$ cd /srv
postgres@db:/srv$ du -sh .
1.2G	.
postgres@db:/srv$ ssh bob@host2
hostname
host2
exit
postgres@db:/srv$ exit
```

`-i` gives the prompt, and `--noediting` keeps `bash` from repeating what you type. `2>&1` is
needed as `bash` writes the prompt to `stderr`: on its own it often overtakes the output of the
command before it, and then `bash` seems to hang. `bash` warns once that there is no job control,
which does no harm. `exit` or Ctrl+D leaves the shell, and `pgshell` returns the exit code of the
command. If the prompt does not show the directory, set it:

```sh
pgshell stream "PS1='\w\$ ' bash --norc --noediting -i 2>&1"
```

Plain `bash` and `ssh bob@host2` have no prompt, so nothing shows that they are waiting: just type
a line, and its output follows. To get a prompt on `host2` too, start `bash` there in the same way:
`ssh bob@host2 'bash --noediting -i 2>&1'`.

Here you type a line locally, and Enter sends it, so the arrow keys and Tab do not reach `bash`,
and Ctrl+C ends the whole stream. [`script/pgsh`](script/pgsh) opens `bash` in a terminal on the
server instead. There they work, as do password prompts and full-screen programs such as `top`:

```sh
script/pgsh
```

- The server needs `script` from util-linux, which most Linux systems have.
- Each key goes to the server and back, which takes a few tenths of a second.
- Ctrl+C goes to the server too. If the connection hangs, close the window.
- The size of the window is taken at the start.

`ssh` runs as the OS user of the server, usually `postgres`, and cannot ask anything:

- that user needs a key that `host2` accepts, or `script/pgsh`, where you can type a password;
- `host2` must be a known host. `ssh -o StrictHostKeyChecking=accept-new bob@host2` adds it
  without a check, so do this only in a network you trust;
- in a script for `bash`, write `ssh -n bob@host2 COMMAND`: without `-n`, `ssh` takes the lines
  that follow it.

Such a key lets everyone who may run programs through PostgreSQL into `host2`.

Any other command will do too:

```sh
pgshell stream 'tail -f /var/log/syslog' < /dev/null     # follow a log until Ctrl+C
tar cz photos | pgshell stream 'tar xz -C /srv'          # send a directory
```

- The input is always passed on. Add `< /dev/null` if there is none.
- If the answers come late, the program keeps its output back, as many do without a terminal.
  `grep --line-buffered`, `sed -u`, `python3 -u` or `stdbuf -oL COMMAND` help.
- Any bytes may be sent. The order of `stdout` relative to `stderr` is not kept; with `2>&1` at
  the end of the command they are one stream.
- After a pause, input may take up to half a second to reach the command.
- Each side holds at most `2 * PGSHELL_CHUNK` bytes of each stream in memory, however long
  the stream is; here `PGSHELL_CHUNK` is limited to 48000. A slow reader slows its writer down.
- It is not a terminal: `vi`, `top` or a password prompt work only in `script/pgsh`.

`PGSHELL_PSQL` must answer each query while its input is still open. A wrapper that first
collects all its input will not do: `stream` gives up after 30 s and starts nothing. If the
session is lost or replaced, `stream` ends with an error. It never reconnects or sends
anything twice, as the command may already have acted on it.

The command may run and be silent for as long as `pgshell` is there. It is stopped when:

| Event | Time |
|---|---|
| `pgshell` is interrupted, e.g. with Ctrl+C, or a local stream fails | at once |
| the session ends | within a second |
| the server hears nothing from `pgshell`, although the session is still open | 30 s |
| a stream is blocked: the command does not read its input, or nobody reads its output | 60 s |
| the command has exited, but a process it started keeps its output open and is silent | 60 s |

The command and its children get `TERM`, and `KILL` 5 seconds later. Then `pgshell` prints what
has happened and exits with a code other than 0; if the server has not confirmed the stop, it
says that the state of the command is unknown. A process that has left the process group of the
command, for example with `setsid`, goes on.

### ssh through stream

To reach `host2` with plain `ssh host2`, add it to `~/.ssh/config` on your machine:

```
Host host2
    User bob
    ProxyCommand pgshell stream 'bash -c "exec 3<>/dev/tcp/%h/%p; cat <&3 & cat >&3"'
```

`ssh` itself then runs on your machine, and only its connection goes through PostgreSQL. So the
terminal works in full, your keys and passwords do not get to the server, and `scp` works too.

- The server looks up the name and connects, so `host2` must be reachable from there. If the name
  differs, add `HostName`; `HostName localhost` is the server itself, if `sshd` runs on it.
- `ssh` needs `pgshell` in `PATH` and `PGSHELL_PSQL` in the environment. To do without, write
  `ProxyCommand env PGSHELL_PSQL='...' /path/to/pgshell stream ...`.
- If the server has `nc`, the command can be shorter: `pgshell stream 'nc %h %p'`.
- When `ssh` ends, `pgshell` prints `interrupted`, which does no harm. The exit code is right.
- Each key takes a few tenths of a second, and large files are slow.

### run

`run` is simpler: it sends all the input first and shows the output after the command has
ended. Without a command it opens a prompt with history, completion and commands of its own to
edit and copy files.

```sh
pgshell run                                  # prompt for commands
pgshell run 'ls -l /srv'                     # one command
pgshell run 'tar tz' - < archive.tgz         # - passes stdin to it
```

`run` with a command exits with its exit code. In the prompt all commands go through one
connection, and the directory, the variables and `$?` pass from one to the next:

```
$ pgshell run
/home/postgres$ cd /srv
/srv$ f='my photo.jpg'
/srv$ ls -l "$f"
/srv$ edit notes.txt
/srv$ upload ~/Pictures/cat.jpg .
/srv$ download photo.jpg /tmp
```

- The arrows bring back the commands of this session; the history is not written to disk.
- Tab completes commands, files and `$variables`. It needs `bash` on the server.
- `upload LOCAL REMOTE` and `download REMOTE LOCAL` copy files over the same connection. Unlike
  the commands of `pgshell`, they accept a directory as the target and hold the file in memory.
- `edit FILE` opens a server file in the local `$VISUAL`, `$EDITOR` or `vi` and writes it back
  after the editor exits. It does not overwrite a file that has changed on the server
  meanwhile: your version then stays in a local temporary file, whose path is printed.
  Without the right to write the file it warns you and opens the copy read-only.
  An editor with a window must wait, for example `EDITOR='code --wait'`.

It is not a terminal on the server:

- each line is a complete command for `bash`, or `sh` if there is none, and its output, with the
  standard error, appears after it has finished;
- commands get no input, so `vi`, `top` or a password prompt do not work;
- functions, aliases and shell options are not kept, and every variable is exported;
- the output of a command that outlives `statement_timeout` is lost: start it with
  `nohup ... > log 2>&1 &`;
- `exit` or Ctrl+D ends the session. Ctrl+C drops the line being typed, but while
  a command runs it ends the session and leaves a small temporary file with the variables on
  the server.

## Copying files

```sh
pgshell upload   photo.jpg /srv/photo.jpg    # to the server
pgshell download /srv/photo.jpg copy.jpg     # from the server
```

- Paths on the server are best absolute: others are relative to its data directory.
- `upload` overwrites the file on the server, but only touches it once all the data has
  arrived. `download` fails if the local file exists.
- `download` writes to `LOCAL.part` and renames it on success. After an interrupted
  `download`, remove the leftover `LOCAL.part` by hand.

## Chunk size

`PGSHELL_CHUNK` sets the number of bytes sent or received per query, 48000 by default.
In a query and its output the data is in base64 and takes a third more space, so by default a
query fits into 64 KiB, a limit some channels have. Without such a limit, larger chunks are faster.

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

## The buffer table

`init` creates one table, `pgshell_buffer`, and functions; nothing else is stored in the
database. All data goes through this table, except for that of `stream`, which uses a temporary
table that holds one answer at a time:

| Column | Content |
|---|---|
| `id` | the transfer: the client's process id and start time in nanoseconds |
| `n` | the number of the chunk, from 0 |
| `data` | the chunk, `PGSHELL_CHUNK` bytes at most |

Every transfer deletes its rows at the end, so normally the table is empty. It is unlogged: it
adds nothing to the WAL, is not replicated and is emptied after a crash of the server.

Rows stay if a `download` or `run` is interrupted. This shows what is in the table and since
when; transfers in progress are there too:

```sql
select id, to_timestamp(split_part(id, '-', 2)::numeric / 1e9) as started,
       count(*) as chunks, pg_size_pretty(sum(length(data))) as size
from pgshell_buffer group by id order by started;
```

Deleted rows keep their space on disk until a vacuum, so the table grows with use even when it
is empty, above all where autovacuum does not process user tables. Its size:

```sql
select pg_size_pretty(pg_total_relation_size('pgshell_buffer'));
```

This removes the leftovers and gives the space back. Run it as the owner of the table and only
when no transfer is in progress, as it would lose its data:

```sql
truncate pgshell_buffer;
```

## Limitations

- `call` works with functions, not procedures, and cannot pass `null` or a plain `-`.
- The result of `call`, the chunk size and the data of the SQL functions `upload`, `download`
  and `run` must be under 512 MB: they are held in memory in hex, which doubles their size,
  and a value is limited to 1 GB. Data sent through `call` with `-` is in base64, so its own
  limit is about 750 MB. The commands `upload`, `download` and `run` have no such limits.
- The server writes a file, or runs a command, in a single query, which must fit into
  `statement_timeout`. This does not limit `stream`, whose queries take about half a second at most.
- Data is part of the query text, so it can end up in the server log if the server logs
  statements.
- If a command given to the SQL function `run` with input has a syntax error, a copy of the input
  stays among the server's temporary files.

## License

[BSD 2-Clause](LICENSE)
