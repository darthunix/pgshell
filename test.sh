#!/usr/bin/env bash
# Runs pgshell against a temporary PostgreSQL cluster (unix socket only).
set -euo pipefail
pgshell=${1:?absolute path to the binary is required}
tools="$(cd "$(dirname "$0")" && pwd)/script/tools.sql"
dir=$(mktemp -d)
trap 'pg_ctl -D "$dir/db" -m immediate stop >/dev/null 2>&1 || true; rm -rf "$dir"' EXIT
cd "$dir"
initdb -D db -U postgres -A trust -E UTF8 --no-locale >/dev/null
pg_ctl -D db -w -l log -o "-c listen_addresses='' -k '$dir' -c log_statement=all" start >/dev/null
unset PGSERVICE PGOPTIONS PGHOSTADDR
unset PGHOST PGPORT PGUSER PGDATABASE
# A path with a space and a trailing database name: the whole command must be parsed.
mkdir 'my bin'
ln -s "$(command -v psql)" 'my bin/psql'
export PGSHELL_PSQL="'$dir/my bin/psql' -X -h '$dir' -p 5432 -U postgres postgres"
query() { psql -XAt -h "$dir" -p 5432 -U postgres postgres -c "$1"; }

fails() { if "$@" >/dev/null 2>&1; then echo "expected a failure: $*" >&2; exit 1; fi; }
count() { query "select count(*) from files where $1"; }

"$pgshell" init files
: > empty
printf 'a\0\n\\.\n\r\377' > small
head -c 3000 /dev/urandom > exact
head -c 5000001 /dev/urandom > big
weird=$'it\'s "\303\251"\t\\.\n$x'
cp small "$weird"
for f in empty small exact big "$weird"; do
  "$pgshell" put files "$f" 1000
  "$pgshell" get files "$f" out
  cmp "$f" out
  rm out
done
[ "$(count "name = 'exact'")" = 3 ]
[ "$(count "name = 'big'")" = 5001 ]
[ "$(count "name = 'big' and n < 5000 and length(data) <> 1000")" = 0 ]

cp big default; "$pgshell" put files default
[ "$(count "name = 'default'")" = 5 ]

# Server-side functions. The first file deliberately has no trailing semicolon.
echo 'create function size(data bytea) returns int language sql as $$ select length(data) $$' > size.sql
cat > fn.sql <<'SQL'
create function digest(data bytea) returns text language sql as $$ select md5(data) $$;
create function head(data bytea, len int, note text) returns table (part bytea, info text)
  language plpgsql as $$ begin return query select substr(data, 1, len), note; end $$;
revoke execute on function digest(bytea) from public;
SQL
"$pgshell" def size.sql
"$pgshell" def fn.sql
[ "$("$pgshell" call size @files:big)" = 5000001 ]
[ "$("$pgshell" call public.size @files:empty)" = 0 ]
[ "$("$pgshell" call digest @files:big)" = "$(openssl md5 < big | sed 's/.* //')" ]
[ "$("$pgshell" call head "@files:$weird" 3 "it's")" = "\\x61000a|it's" ]
query "create role guest login; grant select on files to guest" >/dev/null
guest=${PGSHELL_PSQL/-U postgres/-U guest}
[ "$(PGSHELL_PSQL=$guest "$pgshell" call size @files:big)" = 5000001 ]
PGSHELL_PSQL=$guest fails "$pgshell" call digest @files:big
fails "$pgshell" call size @files:nofile
fails "$pgshell" call nofunc @files:big
fails "$pgshell" call 'size(null);drop table files;--' @files:big
# Any SQL function, not only those over files.
cat > any.sql <<'SQL'
create function add(a int, b int) returns int language sql as $$ select a + b $$;
create function echo(t text) returns text language sql as $$ select t $$;
create function answer() returns int language sql as $$ select 42 $$;
create function same(a bytea, b bytea) returns boolean language sql as $$ select a = b $$;
SQL
"$pgshell" def any.sql
[ "$("$pgshell" call add 2 -3)" = -1 ]
[ "$("$pgshell" call answer)" = 42 ]
[ "$("$pgshell" call echo @@user)" = @user ]
[ "$("$pgshell" call echo a@b:c)" = a@b:c ]
[ "$("$pgshell" call same @files:big @public.files:big)" = t ]
[ "$("$pgshell" call same @files:big @files:small)" = f ]
[ "$("$pgshell" call same - @files:big < big)" = t ]
fails "$pgshell" call echo @files
fails "$pgshell" call size @nosuchtable:big
fails "$pgshell" call size '@files;drop table files:big'

# The - argument is read from stdin as bytea, even beyond the argument length limit.
cat > stdin.sql <<'SQL'
create function mix(data bytea, extra bytea, note text) returns text
  language sql as $$ select length(data) || ' ' || md5(extra) || ' ' || note $$;
SQL
"$pgshell" def stdin.sql
for f in empty small big; do
  [ "$("$pgshell" call mix @files:exact - "it's" < "$f")" = "3000 $(openssl md5 < "$f" | sed 's/.* //') it's" ]
done
fails "$pgshell" call mix @files:exact - - < small

# An error in the middle of an SQL file rolls back all of it.
echo 'create function half(data bytea) returns int language sql as $$ select 1 $$; oops;' > bad.sql
fails "$pgshell" def bad.sql
fails "$pgshell" def nofile.sql
[ "$(query "select count(*) from pg_proc where proname = 'half'")" = 0 ]

# Server-side tools in script/tools.sql: file I/O and running a program via COPY PROGRAM.
# They need perl and the pg_execute_server_program role (here, the local superuser).
# A single bytea result comes back as its raw bytes, so a file rebuilds and output reads as text.
"$pgshell" def "$tools"
srv="$dir/srv"; mkdir "$srv"
[ "$("$pgshell" call upload "$srv/big" @files:big)" = 5000001 ]     # a stored file to the server fs; byte count
cmp big "$srv/big"
"$pgshell" call download "$srv/big" > out; cmp big out; rm out      # and back out, rebuilt byte for byte
printf 'hi\0\377' | "$pgshell" call upload "$srv/small" - >/dev/null   # stdin to the server fs
"$pgshell" call download "$srv/small" > out; cmp "$srv/small" out; rm out
[ "$("$pgshell" call upload "$srv/x" '\x00ff')" = 2 ]               # a plain bytea value
"$pgshell" call download "$srv/x" > out; cmp "$srv/x" out; rm out
fails "$pgshell" call download "$srv/nope"
[ "$("$pgshell" call run 'printf AB')" = AB ]                       # a bytea result reads as text
[ "$(printf abc | "$pgshell" call run 'tr a-z A-Z' -)" = ABC ]
[ "$("$pgshell" call run 'wc -c | tr -dc 0-9' @files:exact)" = 3000 ]
[ "$("$pgshell" call run 'wc -c | tr -dc 0-9' @files:big)" = 5000001 ]  # beyond the argument length limit
[ "$("$pgshell" call run 'echo hi # x')" = hi ]
fails "$pgshell" call download "$srv"                               # a directory
fails "$pgshell" call run 'exit 3'                                  # a non-zero exit fails the call
PGSHELL_PSQL=$guest fails "$pgshell" call upload "$srv/z" @files:big   # lacks the server-program right
[ ! -e "$srv/z" ]
# A text result that is not valid \x-hex passes through unchanged.
[ "$("$pgshell" call digest @files:big)" = "$(openssl md5 < big | sed 's/.* //')" ]
# Output settings left on in a session must not change the result.
cat > settings <<SH
{ printf '%s\n' '\timing on' '\x on' "\pset fieldsep ';'"; cat; } | $PGSHELL_PSQL
SH
(
  export PGSHELL_PSQL="bash '$dir/settings'"
  [ "$("$pgshell" call add 2 3)" = 5 ]
  "$pgshell" get files big out; cmp big out; rm out
)
# Nor may server settings that change literals and the bytea format.
quote="a\\'b"
cp small "$quote"
(
  export PGOPTIONS='-c standard_conforming_strings=off -c bytea_output=escape'
  "$pgshell" put files "$quote"
  "$pgshell" get files "$quote" out; cmp small out; rm out
)
[ "$(query "select count(*) from files where name = 'a\\''b'")" = 1 ]

# A conflict on the fourth chunk rolls back the first three.
cp exact part; cat small >> part
query "insert into files values ('part', 3, '')" >/dev/null
fails "$pgshell" put files part 1000
[ "$(count "name = 'part'")" = 1 ]
fails "$pgshell" get files part out       # chunks 0-2 are missing

# Failures leave no traces in the table or on disk.
before=$(count true)
mkdir somedir
fails "$pgshell" put files big            # already uploaded
fails "$pgshell" put files nofile
fails "$pgshell" put files somedir        # read error
fails "$pgshell" put files small 0
fails "$pgshell" put 'files;drop table files' small
fails "$pgshell" get files nofile out
fails "$pgshell" get nosuchtable big out
fails "$pgshell" get files small big      # OUT exists
PGSHELL_PSQL=false fails "$pgshell" get files big out
PGSHELL_PSQL=false fails "$pgshell" put files small
[ "$(count true)" = "$before" ]
[ ! -e out ] && [ ! -e out.part ]
# A client that takes no arguments, goes on after SQL errors, reports them in its output and
# exits with 0, like an interactive psql behind a wrapper.
cat > client <<SH
#!/usr/bin/env bash
[ \$# = 0 ] || { echo "unknown argument: \$1" >&2; exit 2; }
sed '/ON_ERROR_STOP/d' | $PGSHELL_PSQL 2>&1
exit 0
SH
chmod +x client
(
  export PGSHELL_PSQL="'$dir/client'"
  "$pgshell" init other
  "$pgshell" put other big
  "$pgshell" get other big out
  cmp big out
  rm out
  [ "$("$pgshell" call add 2 3)" = 5 ]
  [ "$("$pgshell" call same @other:big @files:big)" = t ]
  before=$(count true)
  fails "$pgshell" init other             # exists
  fails "$pgshell" put other big          # already uploaded
  fails "$pgshell" put files part 1000    # conflict on the fourth chunk
  fails "$pgshell" get nosuchtable big out
  fails "$pgshell" def bad.sql
  fails "$pgshell" call nofunc
  [ "$(count true)" = "$before" ]
  [ "$(query "select count(*) from pg_proc where proname = 'half'")" = 0 ]
  [ ! -e out ] && [ ! -e out.part ]
  # The server's error is shown even though the client put it in its output.
  message=$("$pgshell" call nofunc 2>&1 || true)
  [[ $message == *'function nofunc() does not exist'* ]]
)
# A session left inside a transaction, open or failed, by an interrupted run.
for left in "insert into other values ('left', 0, '');" 'select 1/0;'; do
  cat > session <<SH
{ echo "begin; $left"; cat; } | '$dir/client'
SH
  [ "$(PGSHELL_PSQL="bash '$dir/session'" "$pgshell" call add 2 3)" = 5 ]
done
[ "$(query "select count(*) from other where name = 'left'")" = 0 ]
# Notices still reach the user, and nothing else appears on stderr.
echo 'create function note() returns int language plpgsql as $$ begin raise notice $n$hey$n$; return 1; end $$' > note.sql
[ -z "$("$pgshell" def note.sql 2>&1)" ]
[ "$("$pgshell" call note 2>&1 >/dev/null)" = 'NOTICE:  hey' ]
if grep -qiE 'statement: *(copy|declare|fetch)' log; then echo 'COPY or a cursor was used' >&2; exit 1; fi
grep -q 'statement: insert into files' log
echo OK
