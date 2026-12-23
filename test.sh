#!/usr/bin/env bash
# Runs pgshell against a temporary PostgreSQL cluster (unix socket only).
# The server needs perl. The groups of checks at the end run at the same time. With `slow`
# as the second argument, runs only the checks that last for a minute.
set -euo pipefail
pgshell=${1:?absolute path to the binary is required}
dir=$(mktemp -d)
trap 'pg_ctl -D "$dir/db" -m immediate stop >/dev/null 2>&1 || true; rm -rf "$dir"' EXIT
cd "$dir"
initdb -D db -U postgres -A trust -E UTF8 --no-locale >/dev/null
# The server's temp files go to tmp, to check that none are left. The mktemp of macOS
# ignores TMPDIR, hence a command of our own.
mkdir tmp server-bin
printf '#!/bin/sh\nexec "%s" "$@" "%s/tmp/XXXXXX"\n' "$(command -v mktemp)" "$dir" > server-bin/mktemp
chmod +x server-bin/mktemp
PATH="$dir/server-bin:$PATH" pg_ctl -D db -w -l log -o "-c listen_addresses='' -k '$dir' -c log_statement=all" start >/dev/null
unset PGSERVICE PGOPTIONS PGHOSTADDR PGSHELL_CHUNK
unset PGHOST PGPORT PGUSER PGDATABASE
# A path with a space and a trailing database name: the whole command must be parsed.
mkdir 'my bin'
ln -s "$(command -v psql)" 'my bin/psql'
export PGSHELL_PSQL="'$dir/my bin/psql' -X -h '$dir' -p 5432 -U postgres postgres"
query() { psql -XAt -h "$dir" -p 5432 -U postgres postgres -c "$1"; }

fails() { if "$@" >/dev/null 2>&1; then echo "expected a failure: $*" >&2; exit 1; fi; }

: > empty
printf 'a\0\n\\.\n\r\377' > small
head -c 3000 /dev/urandom > exact
head -c 5000001 /dev/urandom > big
fails "$pgshell" upload small "$dir/early"   # init has not been run
"$pgshell" init
[ -z "$("$pgshell" init 2>&1)" ]             # may be repeated, and silently

# To the server and back.
files() {
  weird=$'it\'s "\303\251"\t\\.\n$x\\\'y'
  for f in empty small exact big; do
    PGSHELL_CHUNK=1000 "$pgshell" upload "../$f" "$PWD/$weird"   # also overwrites
    cmp "../$f" "$weird"
    PGSHELL_CHUNK=1500 "$pgshell" download "$PWD/$weird" out
    cmp "../$f" out
    rm out
  done
  # By default a query and its output fit into 64 KiB: longer lines are dropped here.
  echo "LC_ALL=C awk 'length < 65536' | $PGSHELL_PSQL | LC_ALL=C awk 'length < 65536'" > narrow
  cp ../big "$weird"
  PGSHELL_PSQL="bash '$PWD/narrow'" "$pgshell" upload "$weird" "$PWD/default"
  PGSHELL_PSQL="bash '$PWD/narrow'" "$pgshell" download "$PWD/default" "$weird 2"
  cmp ../big "$weird 2"
  # Two transfers at the same time.
  "$pgshell" upload ../big "$PWD/a" & one=$!
  "$pgshell" upload ../exact "$PWD/b" & two=$!
  wait $one; wait $two
  cmp ../big a; cmp ../exact b
}

run() {
  [ "$("$pgshell" run 'printf AB')" = AB ]
  [ "$(printf abc | "$pgshell" run 'tr a-z A-Z' -)" = ABC ]
  "$pgshell" run cat - < ../big > out; cmp ../big out
  "$pgshell" run cat - < ../small > out; cmp ../small out
  [ "$("$pgshell" run 'wc -c | tr -dc 0-9' - < ../empty)" = 0 ]
  [ "$(echo unused | "$pgshell" run cat)" = '' ]      # stdin is passed only with -
  [ "$("$pgshell" run 'head -c 1' - < ../exact | wc -c | tr -dc 0-9)" = 1 ]   # input is not read to the end
  [ "$("$pgshell" run 'echo hi # x')" = hi ]
  # Output of one chunk, with the line "0 0" before it, takes one session, more takes two.
  echo "echo x >> '$PWD/sessions'; exec $PGSHELL_PSQL" > count
  for size in 1:1 996:1 997:2 3000:2; do
    : > sessions
    PGSHELL_PSQL="bash '$PWD/count'" PGSHELL_CHUNK=1000 \
      "$pgshell" run "head -c ${size%:*} '$dir/exact'" > out
    head -c "${size%:*}" ../exact | cmp - out
    [ "$(grep -c x sessions)" = "${size#*:}" ]
  done
  # The exit code and the standard error are those of the command.
  for chunk in 1 3 48000; do
    code=0
    PGSHELL_CHUNK=$chunk "$pgshell" run 'cat; echo oops >&2; exit 3' - < ../small > out 2> err || code=$?
    [ $code = 3 ]; cmp ../small out; [ "$(cat err)" = oops ]
  done
  code=0; "$pgshell" run '(' - < ../small 2> err || code=$?
  [ $code != 0 ]; grep -qi 'syntax error' err
  if grep -q pgshell_run err; then echo 'an SQL error for an error of the command' >&2; exit 1; fi
}

# The prompt: one connection, and commands that see what the previous ones did.
shell() {
  mkdir "it's" gone
  cat > commands <<EOF
cd "$PWD/it's"
pwd
cd /
cd -
x="a 'b'"
echo "\$x"
unset x; echo "[\$x]"
sh -c 'exit 7'
echo \$?
(
echo \$?
echo a | tr a b | while read l; do echo "<\$l>"; done
nofunc 2>/dev/null
x=kept
sh -c 'kill -9 \$PPID'
cd "$PWD/gone"; rmdir "$PWD/gone"
echo must not run
pwd; echo \$x
printf 'a\\0b'
cat '$dir/exact'
exit
echo must not run
EOF
  {
    printf '%s\n' "$PWD/it's" "$PWD/it's" "a 'b'" '[]' 7 syntax
    printf '%s\n' "$(sh -c "trap 'echo \$?' EXIT; eval '('" 2>/dev/null)" '<b>' gone / kept
    printf 'a\0b'
    cat ../exact
  } > want
  echo "echo x >> '$PWD/sessions'; exec $PGSHELL_PSQL" > count
  PGSHELL_PSQL="bash '$PWD/count'" PGSHELL_CHUNK=1000 "$pgshell" run < commands 2>/dev/null |
    LC_ALL=C sed -e 's/^.*[Ss]yntax error.*/syntax/' -e 's/^.*cd: .*gone.*/gone/' > got
  cmp want got
  [ "$(cat sessions)" = x ]
  # The variables do not get into the log.
  [ "$(printf 'x=$((123456000 + 789))\necho $x\n' | "$pgshell" run)" = 123456789 ]
  if grep -q 123456789 ../log; then echo 'a variable is in the log' >&2; exit 1; fi
  PGSHELL_PSQL=false fails "$pgshell" run < commands
}

# upload and download in the prompt.
copy() {
  mkdir here there
  cp ../big "here/it's a"
  # A local ~ and $x are local, and the others are of the server.
  HOME="$PWD/here" x=big "$pgshell" run <<EOF > out 2>&1
cd '$PWD/there'
x=remote
upload "$dir/\$x" \$x
echo 1 \$?
upload ~/it\\'s\\ a .
upload '$dir/empty' "a  b"
echo 2 \$?
download \$x '$PWD/here/big'
download "it's a" '$PWD/here/copy'
download '$PWD/there/a  b' '$PWD/here'
echo 3 \$?
download \$x '$PWD/here/big'
echo 4 \$?
download nofile '$PWD/here/nofile'
echo 5 \$?
download . '$PWD/here/dir'
echo 6 \$?
upload '$PWD/nofile' x
echo 7 \$?
upload '$dir/small' /nodir/x
echo 8 \$?
upload '$dir/small'
download a b c
upload '$dir/small' (
upload ( x
echo 9 \$?
EOF
  cmp ../big there/remote; cmp ../big "there/it's a"; cmp ../empty 'there/a  b'
  cmp ../big here/big; cmp ../big here/copy; cmp ../empty 'here/a  b'
  [ "$(ls here | wc -l | tr -dc 0-9)" = 4 ] && [ "$(ls there | wc -l | tr -dc 0-9)" = 3 ]
  [ "$(grep -c '^[123] 0$' out)" = 3 ] && [ "$(grep -c '^[456789] 1$' out)" = 6 ]
  grep -q 'already exists' out; [ "$(grep -c '^pgshell: usage' out)" = 2 ]
}

# edit in the prompt, with scripts for the editor. Their files go to a directory of ours.
edit() {
  mkdir local remote
  export TMPDIR="$PWD/local" name="$PWD/remote/it's a.txt"
  run_edit() { VISUAL=$1; export VISUAL; printf '%s\n' "name=\"$name\"" "$2" 'echo "status $?"' | "$pgshell" run 2>&1; }
  cp ../small "$name"; chmod 750 "$name"
  [ "$(run_edit "cp ../big" 'edit "$name"')" = 'status 0' ]
  cmp ../big "$name"; [ -x "$name" ]
  VISUAL="cp '$dir/exact'" PGSHELL_CHUNK=1000 "$pgshell" run <<< "cd '$PWD/remote'
edit it\\'s\\ a.txt"
  cmp ../exact "$name"
  # A new file, an empty result, no changes.
  [ "$(run_edit "cp ../small" "edit '$PWD/remote/new'")" = 'status 0' ]; cmp ../small remote/new
  [ "$(run_edit "cp ../empty" "edit '$PWD/remote/new'")" = 'status 0' ]; cmp ../empty remote/new
  run_edit true "edit '$PWD/remote/none'" > out; grep -q 'no changes' out
  [ ! -e remote/none ] && [ -z "$(ls local)" ]
  # The file is not touched, and the edited copy is kept: changed or removed meanwhile, a
  # failure of the editor, no rights.
  cp ../small remote/f
  for editor in "echo theirs > '$PWD/remote/f'; cp ../exact" "rm '$PWD/remote/f'; cp ../exact" \
      "f() { cp ../exact \"\$1\"; return 1; }; f"; do
    cp ../small remote/f
    run_edit "$editor" "edit '$PWD/remote/f'" > out
    grep -q 'not saved' out; grep -q 'status 1' out
    cmp ../exact local/*/f; rm -r local/*
    [ ! -e remote/f ] || ! cmp -s ../exact remote/f
  done
  # Without the right to write there is a warning before the editor starts.
  cp ../small remote/f; chmod 400 remote/f; mkdir remote/ro; chmod 500 remote/ro
  for file in f ro/f; do
    run_edit "echo started; cp -f ../exact" "edit '$PWD/remote/$file'" > out
    [[ $(cat out) == *'no write permission'*started*'not saved'*'status 1' ]]
    cmp ../exact local/*/f; rm -rf local/*
  done
  cmp ../small remote/f; [ ! -e remote/ro/f ]
  run_edit '[ -w "$1" ] || echo read-only; true' "edit '$PWD/remote/f'" > out
  grep -q read-only out; grep -q 'no changes' out
  # Not readable: the editor does not start.
  chmod 0 remote/f
  run_edit 'echo started; true' "edit '$PWD/remote/f'" > out
  grep -q 'Permission denied' out; grep -q 'status 1' out
  if grep -q started out; then exit 1; fi
  # Nothing to edit.
  for args in '' 'a b' "'$PWD/remote'" '('; do
    run_edit "cp ../small" "edit $args" > out
    if grep -q 'status 0' out; then echo "edit $args has not failed" >&2; exit 1; fi
  done
  [ -z "$(ls local)" ]
}

errors() {
  query 'create role guest login; grant select, insert, delete on pgshell_buffer to guest' >/dev/null
  guest=${PGSHELL_PSQL/-U postgres/-U guest}
  mkdir somedir
  PGSHELL_PSQL=$guest fails "$pgshell" upload ../small "$PWD/z"   # lacks the server-program right
  PGSHELL_PSQL=$guest fails "$pgshell" init
  [ "$(PGSHELL_PSQL=$guest "$pgshell" init 2>&1 | wc -l | tr -dc 0-9)" -le 3 ]   # not the whole script
  fails "$pgshell" upload nofile "$PWD/z"
  fails "$pgshell" upload somedir "$PWD/z"              # read error
  for size in 0 -1 x ''; do PGSHELL_CHUNK=$size fails "$pgshell" upload ../small "$PWD/z"; done
  PGSHELL_PSQL=false fails "$pgshell" upload ../small "$PWD/z"
  [ ! -e z ]
  fails "$pgshell" upload ../small "$PWD/nodir/z"
  fails "$pgshell" download "$PWD/nofile" out
  fails "$pgshell" download "$PWD/somedir" out
  PGSHELL_PSQL=false fails "$pgshell" download "$dir/big" out
  # The second session, which takes the chunks, fails: they must be deleted.
  cat > second <<EOF
n=\$(cat '$PWD/runs' 2>/dev/null || echo 0); echo \$((n + 1)) > '$PWD/runs'
[ \$n = 1 ] && exit 1
exec $PGSHELL_PSQL
EOF
  PGSHELL_PSQL="bash '$PWD/second'" fails "$pgshell" download "$dir/big" out
  [ "$(cat runs)" = 3 ]
  [ ! -e out ] && [ ! -e out.part ]
  echo mine > out
  fails "$pgshell" download "$dir/big" out              # exists
  [ "$(cat out)" = mine ]
  fails "$pgshell" run cat extra
  fails "$pgshell" put files ../small
}

# def and call, and the functions for use in SQL.
functions() {
  # The first file deliberately has no trailing semicolon.
  echo 'create function size(data bytea) returns int language sql as $$ select length(data) $$' > size.sql
  cat > fn.sql <<'SQL'
create function head(data bytea, len int, note text) returns table (part bytea, info text)
  language plpgsql as $$ begin return query select substr(data, 1, len), note; end $$;
create function add(a int, b int) returns int language sql as $$ select a + b $$;
create function echo(t text) returns text language sql as $$ select t $$;
create function answer() returns int language sql as $$ select 42 $$;
create function mix(data bytea, extra bytea, note text) returns text
  language sql as $$ select length(data) || ' ' || md5(extra) || ' ' || note $$;
create function note() returns int language plpgsql as $$ begin raise notice 'hey'; return 1; end $$;
SQL
  "$pgshell" def size.sql
  [ -z "$("$pgshell" def fn.sql 2>&1)" ]
  [ "$("$pgshell" call public.size - < ../empty)" = 0 ]
  [ "$("$pgshell" call head - 3 "it's" < ../small)" = "\\x61000a|it's" ]
  [ "$("$pgshell" call add 2 -3)" = -1 ]
  [ "$("$pgshell" call answer)" = 42 ]
  [ "$("$pgshell" call echo @@a:b)" = @@a:b ]
  for f in empty small big; do
    [ "$("$pgshell" call mix '\x0102' - "it's" < "../$f")" = "2 $(openssl md5 < "../$f" | sed 's/.* //') it's" ]
  done
  fails "$pgshell" call mix - - x < ../small
  fails "$pgshell" call nofunc
  fails "$pgshell" call 'size(null);drop table pgshell_buffer;--' x
  # Notices still reach the user.
  [ "$("$pgshell" call note 2>&1 >/dev/null)" = 'NOTICE:  hey' ]
  echo 'begin; create function own() returns int language sql as $$ select 1 $$; commit;' > own.sql
  "$pgshell" def own.sql 2>/dev/null
  # An error in the middle of an SQL file rolls back all of it.
  echo 'create function half() returns int language sql as $$ select 1 $$; oops;' > bad.sql
  fails "$pgshell" def bad.sql
  fails "$pgshell" def nofile.sql
  [ "$(query "select count(*) from pg_proc where proname = 'half'")" = 0 ]

  [ "$("$pgshell" call upload "$PWD/x" - < ../big)" = 5000001 ]; cmp ../big x
  "$pgshell" call download "$PWD/x" > out; cmp ../big out
  "$pgshell" call run cat - < ../small > out; cmp ../small out
  [ "$("$pgshell" call run 'printf AB')" = AB ]
  fails "$pgshell" call run 'exit 3'
  for scs in on off; do
    [ "$(PGOPTIONS="-c standard_conforming_strings=$scs" \
      query "select upload('$PWD/y', run('tr a b', download('$dir/small')))")" = 8 ]
    LC_ALL=C tr a b < ../small | cmp - y
  done
  fails query 'select upload(null, null)'
}

wrappers() {
  # A client that takes no arguments, goes on after SQL errors, reports them in its output
  # and exits with 0, like an interactive psql behind a wrapper.
  cat > client <<EOF
#!/usr/bin/env bash
[ \$# = 0 ] || { echo "unknown argument: \$1" >&2; exit 2; }
sed '/ON_ERROR_STOP/d' | $PGSHELL_PSQL 2>&1
exit 0
EOF
  chmod +x client
  (
    export PGSHELL_PSQL="'$PWD/client'"
    "$pgshell" init
    "$pgshell" upload ../big "$PWD/x"
    "$pgshell" download "$PWD/x" out; cmp ../big out; rm out
    "$pgshell" run cat - < ../small > out; cmp ../small out; rm out
    [ "$("$pgshell" call int4pl 2 3)" = 5 ]
    fails "$pgshell" upload ../small "$PWD/nodir/x"
    fails "$pgshell" download "$PWD/nofile" out
    fails "$pgshell" run 'exit 3'
    [ ! -e out ] && [ ! -e out.part ]
    # The server's error is shown even though the client put it in its output.
    message=$("$pgshell" call nofunc 2>&1 || true)
    [[ $message == *'function nofunc() does not exist'* ]]
  )
  # A client that sends a line only after the answer to the one before, to a server that
  # does not let a transaction wait for long.
  cat > lines <<EOF
while IFS= read -r line; do sleep 0.02; printf '%s\n' "\$line"; done | $PGSHELL_PSQL
EOF
  (
    export PGSHELL_PSQL="bash '$PWD/lines'" PGOPTIONS='-c idle_in_transaction_session_timeout=2s'
    "$pgshell" init
    code=0; "$pgshell" stream 'cat; exit 3' < ../exact > out || code=$?
    [ $code = 3 ]; cmp ../exact out; rm out
  )
  # A session left inside a transaction, open or failed, by an interrupted run.
  for left in "insert into pgshell_buffer values ('left', 0, '');" 'select 1/0;'; do
    echo "{ echo \"begin; $left\"; cat; } | '$PWD/client'" > session
    [ "$(PGSHELL_PSQL="bash '$PWD/session'" "$pgshell" call int4pl 2 3)" = 5 ]
  done
  # Settings left on in a session, of psql and of the server, must not change the result.
  cat > settings <<EOF
{ printf '%s\n' '\timing on' '\x on' "\pset fieldsep ';'"; cat; } | $PGSHELL_PSQL
EOF
  (
    export PGSHELL_PSQL="bash '$PWD/settings'"
    export PGOPTIONS='-c standard_conforming_strings=off -c bytea_output=escape'
    [ "$("$pgshell" call int4pl 2 3)" = 5 ]
    "$pgshell" upload ../big "$PWD/a\\'b"; cmp ../big "a\\'b"
    "$pgshell" download "$PWD/a\\'b" out; cmp ../big out
  )
}

# A wrapper that goes on with a new psql after line $k: the transaction is lost, so either
# all is done or the command fails, and never is a part of the data used. A database of its
# own, as rows stay in the buffer when the session that deletes them is lost too.
swaps() {
  query 'create database swaps' >/dev/null
  export PGSHELL_PSQL="${PGSHELL_PSQL% postgres} swaps"
  "$pgshell" init
  cat > swap <<EOF
cat > in; { head -\$k in | $PGSHELL_PSQL; tail -n +\$((k + 1)) in | $PGSHELL_PSQL; } 2>&1
exit 0
EOF
  export PGSHELL_CHUNK=1000 k
  local ok=0 failed=0
  for ((k = 1; k <= 26; k++)); do
    rm -f x
    if PGSHELL_PSQL='bash ./swap' "$pgshell" upload ../exact "$PWD/x" 2>/dev/null
    then cmp ../exact x; ok=$((ok + 1))
    else [ ! -e x ] || cmp ../exact x; failed=$((failed + 1)); fi
    if PGSHELL_PSQL='bash ./swap' "$pgshell" run "tee '$PWD/x'" - < ../exact > out 2>/dev/null
    then cmp ../exact out; fi
    cmp ../exact x 2>/dev/null || [ ! -s x ]
  done
  [ $ok -gt 0 ] && [ $failed -gt 5 ]
}

# Each local Perl test runs with its own alarm, so a stalled check cannot
# leave a separate watchdog running. Arguments after the test go to @ARGV.
stream_case() {
  local name=$1 seconds=$2 body=$3
  shift 3
  perl -Mstrict -Mwarnings -e '
    {
      my ($name, $seconds) = splice @ARGV, 0, 2;
      $SIG{ALRM} = sub {
        print STDERR "stream test $name timed out after ${seconds}s\n";
        exit 124;
      };
      alarm $seconds;
    }
  ' -e "$body" -- "$name" "$seconds" "$@"
}

# Starts `pgshell stream` for a case; its command comes with the arguments of the case.
stream_lib='
  use IPC::Open3; use Symbol "gensym"; use Time::HiRes qw(sleep time);
  my $pgshell = shift @ARGV;
  $SIG{INT} = "DEFAULT";   # bash ignores it in background jobs
  my ($pid, $in, $out, $err);
  sub start {
    $pid = open3($in, $out, $err = gensym, $pgshell, "stream", @_);
    binmode $_ for $in, $out, $err;
    select((select($in), $| = 1)[0]);
  }
  sub all { local $/; my $text = readline $_[0]; defined $text ? $text : "" }
  sub expect { my ($got, $want) = @_; $got =~ $want or die "got: $got, expected: $want\n" }
  sub code { waitpid $pid, 0; $? & 127 ? "signal" : $? >> 8 }
  # Whether the process on the server has disappeared within the time.
  sub gone {
    my ($process, $seconds) = @_;
    for (my $end = time + $seconds; time < $end; sleep 0.05) { return 1 if !kill 0, $process }
    0
  }
'
streams() { local name=$1 seconds=$2 body=$3; shift 3; stream_case "$name" "$seconds" "$stream_lib$body" "$pgshell" "$@"; }

stream() {
  # Check the test runner itself, including both ways a case can fail.
  local code=0
  stream_case binary 5 'print while <STDIN>' < ../small > out
  cmp ../small out
  stream_case failure 5 'exit 23' || code=$?
  [ "$code" = 23 ]
  code=0
  stream_case stalled 1 'sleep 5' 2> err || code=$?
  [ "$code" = 124 ]
  grep -Fxq 'stream test stalled timed out after 1s' err

  for args in '' 'cat -'; do
    code=0; "$pgshell" stream $args 2> err || code=$?
    [ $code = 2 ]; grep -q '^pgshell stream ' err
  done
  for size in 0 x; do PGSHELL_CHUNK=$size fails "$pgshell" stream 'touch started'; done
  PGSHELL_PSQL="${PGSHELL_PSQL/-U postgres/-U streamer}"
  query 'create role streamer login' > /dev/null
  code=0; "$pgshell" stream "touch '$PWD/started'" 2> err || code=$?
  [ $code = 1 ]; grep -q '^pgshell: the server did not start the command' err
  [ ! -e started ]
  PGSHELL_PSQL="${PGSHELL_PSQL/-U streamer/-U postgres}"

  # One command and one session for all bytes, and the answers come while the input is open.
  echo "echo x >> '$PWD/sessions'; exec $PGSHELL_PSQL" > count
  PGSHELL_PSQL="bash '$PWD/count'" streams dialog 20 '
    start(shift @ARGV);
    sysread $out, my $text, 100; expect($text, qr/^hello$/);
    for my $byte ("a", "\0", "\n") {
      syswrite $in, $byte;
      sysread $out, $text, 100; expect($text, qr/^\Q$byte\E\z/);
    }
    close $in;
    expect(all($out), qr/^bye\z/); expect(all($err), qr/^oops\z/); expect(code(), qr/^3$/);
  ' "echo x >> '$PWD/starts'; perl -e '\$| = 1; print qq(hello); print \$b while sysread STDIN, \$b, 1; print q(bye)'
     printf oops >&2; exit 3"
  [ "$(cat starts)" = x ]; [ "$(cat sessions)" = x ]

  # All the streams at the same time, in blocks of different sizes.
  "$pgshell" stream "cat '$dir/big' & cat '$dir/exact' >&2 & cat > '$PWD/in'; wait" < ../big > out 2> err
  cmp ../big in; cmp ../big out; cmp ../exact err
  for chunk in 1 1000 1000000; do
    f=big; [ $chunk != 1000 ] || f=exact; [ $chunk != 1 ] || f=small
    PGSHELL_CHUNK=$chunk "$pgshell" stream 'tee /dev/stderr' < "../$f" > out 2> err
    cmp "../$f" out; cmp "../$f" err
  done
  [ "$("$pgshell" stream 'wc -c | tr -dc 0-9' < ../empty)" = 0 ]
  # Longer lines are dropped here, in both directions.
  cat > narrow <<END
perl -ne 'BEGIN { \$| = 1 } print if length() <= 65536' | $PGSHELL_PSQL | perl -ne 'BEGIN { \$| = 1 } print if length() <= 65536'
END
  PGSHELL_PSQL="bash '$PWD/narrow'" "$pgshell" stream cat < ../big > out; cmp ../big out

  # The command does not have to read its input, and the input may be endless.
  [ "$(yes | "$pgshell" stream 'head -c 1; echo')" = y ]
  code=0; "$pgshell" stream 'kill -9 $$' < /dev/null || code=$?; [ $code = 137 ]
  code=0; "$pgshell" stream '(' < /dev/null 2> err || code=$?
  [ $code != 0 ]; grep -qi 'syntax error' err

  # A full stdout does not hold up the rest, and nothing is lost when it is read again.
  streams paused 30 '
    start(shift @ARGV);
    sleep 1;
    for (1 .. 5) { print $in "line $_\n"; expect(scalar readline $err, qr/^line $_$/) }
    close $in;
    open my $file, "<", shift @ARGV; binmode $file;
    all($out) eq all($file) or die "the output differs\n";
    expect(code(), qr/^0$/);
  ' "cat '$dir/big' & while read -r l; do echo \"\$l\" >&2; done; wait" "$dir/big"

  # Its reader is gone: the command is stopped.
  { "$pgshell" stream 'echo $$; exec yes' < /dev/null 2> err || echo $? > code; } | head -n 1 > pid
  [ "$(cat code)" = 1 ]; grep -q '^pgshell: stdout: .*; the command has been stopped' err
  fails kill -0 "$(cat pid)"

  # The server holds two blocks of each stream, the rest waits in the pipes.
  psql -XAt -h "$dir" -p 5432 -U postgres postgres > out <<END
select pgshell_stream_start('x', 'perl -e "while (syswrite STDOUT, q(x) x 1000) { open F, q(>), q($PWD/written); print F ++\\\$n; close F }"', 1000);
select pg_sleep(1);
select max(split_part(pgshell_stream('x', encode(repeat('x', 1000)::bytea, 'base64'), 'poll 0 0 1 0 0'), ' ', 1)::int)
  from generate_series(1, 80);
END
  accepted=$(tail -n 1 out)
  [ "$accepted" -ge 2000 ]; [ "$accepted" -le $((2000 + 65536)) ]
  [ "$(cat written)" -ge 2 ]; [ "$(cat written)" -le $((3 + 66)) ]
}

# A database where the server waits for 3 s, not 30, for a sign of life, and for 1 s, not 5,
# after TERM.
stream_stop() {
  query 'create database stream' > /dev/null
  export PGSHELL_PSQL="${PGSHELL_PSQL% postgres} stream"
  "$pgshell" init
  query_stream() { psql -XAt -v ON_ERROR_STOP=1 -h "$dir" -p 5432 -U postgres stream -c "$1"; }
  query_stream "select pg_get_functiondef('pgshell_stream_start'::regproc)" > start.sql
  sed 's/($lease, $grace) = (30, 5)/($lease, $grace) = (3, 1)/' start.sql > quick.sql
  fails cmp start.sql quick.sql
  "$pgshell" def quick.sql

  # While we are alive, the command may be silent for longer than the server waits for us.
  "$pgshell" stream 'sleep 5; exit 4' < /dev/null & silent=$!
  for signal in INT TERM HUP; do
    streams "signal $signal" 15 '
      start("echo \$\$; sleep 100 & sleep 200; echo no");
      chomp(my $process = readline $out);
      my $start = time;
      kill $ARGV[0], $pid;
      expect(all($err), qr/^pgshell: interrupted; the command has been stopped, its output may be incomplete$/);
      expect(all($out), qr/^\z/); expect(code(), qr/^1$/);
      time - $start < 3 or die "slow\n";
      gone($process, 0.1) or die "still runs\n";
    ' $signal
  done
  # Ctrl+C in a terminal reaches psql too, so there is nobody to confirm the stop.
  streams terminal 15 '
    setpgrp;
    start("echo \$\$; sleep 100 & sleep 200");
    chomp(my $process = readline $out);
    $SIG{INT} = "IGNORE"; kill "INT", 0;
    expect(my $text = all($err), qr/^pgshell: interrupted; the (state of the )?command /m);
    $text =~ /perl/ and die "the text of a script in the error: $text\n"; expect(code(), qr/^1$/);
    gone($process, 2.5) or die "still runs\n";
  '
  # KILL comes after TERM. The process has its number in the output and a copy in a file.
  streams stubborn 15 '
    start("trap \"echo x >> $ARGV[0]\" TERM; echo \$\$; while :; do sleep 0.1; done");
    chomp(my $process = readline $out);
    my $start = time;
    kill "TERM", $pid;
    expect(all($err), qr/interrupted; the command has been stopped/);
    time - $start > 0.9 or die "killed too early\n";
    gone($process, 0.1) or die "still runs\n";
  ' "'$PWD/terms'"
  [ "$(cat terms)" = x ]   # TERM was sent once
  # So does a child that has nothing to do with the output, after the command itself is gone.
  streams child 15 '
    start("(trap \"\" TERM; exec sleep 100) > /dev/null 2>&1 & echo \$!; wait");
    chomp(my $process = readline $out);
    sleep 0.3;
    kill "TERM", $pid;
    expect(all($err), qr/interrupted; the command has been stopped/);
    gone($process, 0.1) or die "still runs\n";
  '

  streams lease 20 '
    start("echo \$\$; exec sleep 100");
    chomp(my $process = readline $out);
    kill "STOP", $pid;
    my $start = time;
    gone($process, 2) and die "stopped too early\n";
    gone($process, 4) or die "still runs\n";
    kill "CONT", $pid;
    expect(all($err), qr/^pgshell: .*its output may be incomplete$/m); expect(code(), qr/^1$/);
  '
  # The session is lost. Nobody can control the command any more, so the server is quick.
  echo "echo \$\$ > '$PWD/psql'; exec $PGSHELL_PSQL" > known
  PGSHELL_PSQL="bash '$PWD/known'" streams lost 15 '
    start("echo \$\$; exec sleep 100");
    chomp(my $process = readline $out);
    open my $file, "<", "psql"; kill "KILL", readline $file;
    expect(all($err), qr/^pgshell: psql exited.*the state of the command is unknown/m);
    expect(code(), qr/^1$/);
    gone($process, 2.5) or die "still runs\n";
  '
  # The client disappears before it learns that the command has started.
  query_stream "select pgshell_stream_start('x', 'echo \$\$ > ''$PWD/early''; exec sleep 100', 1000)" > out
  [ "$(cat out)" = ok ]
  stream_case early 5 'open my $f, "<", "early"; my $p = <$f>; select undef, undef, undef, 0.05 while kill 0, $p'
  fails query_stream "begin; select pgshell_stream_start('x', 'echo \$\$ > ''$PWD/early''; exec sleep 100', 1000); select 1/0"
  stream_case rollback 5 'open my $f, "<", "early"; my $p = <$f>; select undef, undef, undef, 0.05 while kill 0, $p'

  # A process that has left the output open: the exited command is not a zombie meanwhile.
  streams zombie 15 '
    start("echo \$\$; sleep 2 & exit 5");
    close $in;
    chomp(my $process = readline $out);
    gone($process, 1) or die "a zombie\n";
    waitpid($pid, 1) and die "has not waited for the output\n";
    expect(all($out), qr/^\z/); expect(code(), qr/^5$/);
  '
  code=0; wait $silent || code=$?; [ $code = 4 ]
}

# Wrappers that lose the session, stop answering or do not exit, and another session.
stream_psql() {
  streams neighbor 15 '
    my ($command, $dir) = @ARGV;
    start("echo hello; cat");
    readline $out;
    my @dirs = grep { -d } glob "\Q$dir\E/tmp/*" or die "no directory\n";
    for my $stream (@dirs, "") {
      for my $request ("stop 1", "poll 1000 1000 0 0 0") {
        my $set = $stream ? "create temp table pgshell_stream_answer (head text, stdout bytea, stderr bytea);
          set pgshell.stream = \$q\$x $stream\$q\$;" : "";
        open my $psql, "|-", "$command >/dev/null 2>neighbor";
        print $psql "\\set ON_ERROR_STOP on\n$set select pgshell_stream(\$q\$x\$q\$, \$q\$\$q\$, \$q\$$request\$q\$);\n";
        close $psql and die "another session has got in\n";
        open my $file, "<", "neighbor";
        expect(all($file), $stream ? qr/^ERROR:  pgshell_stream: the (stream belongs to another session|command is not running any more)$/m
          : qr/^ERROR:  unrecognized configuration parameter "pgshell.stream"$/m);
      }
    }
    print $in "still here\n"; close $in;
    expect(all($out), qr/^still here$/); expect(code(), qr/^0$/);
  ' "$PGSHELL_PSQL" "$dir"

  # After the first answer about the command all goes to a new session.
  cat > swap <<END
while IFS= read -r line; do
  printf '%s\n' "\$line"
  case \$line in *"'poll "*) IFS= read -r line; printf '%s\n' "\$line"; break;; esac
done | $PGSHELL_PSQL
echo x >> '$PWD/swapped'
exec $PGSHELL_PSQL
END
  PGSHELL_PSQL="bash '$PWD/swap'" streams swap 15 '
    start(shift @ARGV);
    expect(all($err), qr/^pgshell: the server reported an error; the state of the command is unknown/m);
    expect(code(), qr/^1$/);
  ' "echo \$\$ >> '$PWD/starts'; exec cat"
  [ "$(cat swapped)" = x ]; [ "$(wc -l < starts | tr -dc 0-9)" = 1 ]
  stream_case swapped 5 'open my $f, "<", "starts"; my $p = <$f>; select undef, undef, undef, 0.05 while kill 0, $p'

  # With exec it is our own child everywhere: dash would stay between us.
  # psql stops answering, and with a lot of input it stops reading too: we can be interrupted.
  echo "echo \$\$ > '$PWD/psql'; exec $PGSHELL_PSQL" > known
  for input in 0 1000000; do
    PGSHELL_PSQL="exec bash '$PWD/known'" streams "stuck $input" 20 '
      start("echo \$\$; exec cat > /dev/null");
      chomp(my $process = readline $out);
      open my $file, "<", "psql"; chomp(my $psql = readline $file); kill "STOP", $psql;
      if (!fork) { $SIG{PIPE} = "DEFAULT"; syswrite $in, "x" x 1000 for 1 .. $ARGV[0] / 1000; exit }
      close $in;
      sleep 0.5;
      my $start = time;
      kill "TERM", $pid;
      expect(all($err), qr/^pgshell: interrupted; the state of the command is unknown/m);
      expect(code(), qr/^1$/);
      time - $start < 8 or die "slow\n";
      gone($psql, 1) or die "psql is left\n";
      gone($process, 3) or die "still runs\n";
    ' $input
  done
  # The end of the input does not make this one exit.
  echo "$PGSHELL_PSQL; exec sleep 7" > lazy
  PGSHELL_PSQL="exec bash '$PWD/lazy'" streams lazy 5 '
    start("exit 6"); close $in; expect(all($err), qr/^\z/); expect(code(), qr/^6$/)'
  # An answer without an end.
  PGSHELL_PSQL="yes | tr -d '\\n'" streams endless 5 '
    start("cat"); expect(all($err), qr/^pgshell: psql returned a line longer than 64 KiB$/m); expect(code(), qr/^1$/)'
  # All that is printed by us is on stderr.
  code=0; PGSHELL_PSQL=false "$pgshell" stream cat > out 2> err < /dev/null || code=$?
  [ $code = 1 ]; [ ! -s out ]; grep -q '^pgshell: psql exited' err
}

# These last for a minute, as the times are real; see tests/roundtrip.rs.
slow_open() {
  # A wrapper that collects its input to the end does not start the command.
  echo "sql=\$(cat); $PGSHELL_PSQL <<< \"\$sql\"" > collect
  PGSHELL_PSQL="bash '$PWD/collect'" streams collect 40 '
    start("touch $ARGV[0]");
    my $start = time;
    expect(all($err), qr/^pgshell: no answer from psql in 30 s/m); expect(code(), qr/^1$/);
    time - $start < 35 or die "slow\n";
  ' "'$PWD/started'"
  [ ! -e started ]
}

slow_stuck() {
  streams stuck 80 '
    start("echo \$\$ >&2; while echo tick >&2; do sleep 1; done & exec cat /dev/zero");
    chomp(my $process = readline $err);
    my $start = time;
    my $text = all($err);
    expect($text, qr/^(tick\n){55,}/);
    expect($text, qr/^pgshell: stdout has been blocked for 60 s; the command has been stopped, its output may be incomplete$/m);
    time - $start > 59 or die "too early\n";
    expect(code(), qr/^1$/);
    gone($process, 0.1) or die "still runs\n";
  '
}

slow_input() {
  streams input 80 '
    start("exec sleep 100");
    $SIG{PIPE} = "IGNORE";
    1 while syswrite $in, "x" x 1000;
    expect(all($err), qr/^pgshell: stdin has been blocked for 60 s; the command has been stopped/m);
    expect(code(), qr/^1$/);
  '
}

slow_left() {
  # The output of the process that is left behind starts the time again.
  streams left 100 '
    start("(sleep 20; echo late; exec sleep 100) & echo \$!; exit 5");
    chomp(my $process = readline $out);
    my $start = time;
    expect(all($err), qr/^pgshell: the command exited with 5, but .*; the command has been stopped/m);
    time - $start > 79 or die "too early\n";
    expect(all($out), qr/^late$/); expect(code(), qr/^1$/);
    gone($process, 0.1) or die "still runs\n";
  '
}

test_groups=(files run shell copy edit errors functions wrappers swaps stream stream_stop stream_psql)
[ "${2:-}" != slow ] || test_groups=(slow_open slow_stuck slow_input slow_left)
pids=()
for group in "${test_groups[@]}"; do
  mkdir "$group.d"
  (cd "$group.d"; $group) & pids+=($!)
done
failed=0
i=0
for group in "${test_groups[@]}"; do
  wait "${pids[$i]}" || { echo "failed: $group" >&2; failed=1; }
  i=$((i + 1))
done
[ $failed = 0 ]

# The server needs a moment to clean up after a lost session.
for _ in $(seq 50); do [ -n "$(ls tmp)" ] || break; sleep 0.1; done
# A broken command leaves its input behind (see script/tools.sql); this also proves that
# the check of tmp works.
[ -z "$(ls tmp)" ] || { echo "left on the server: $(ls tmp)" >&2; exit 1; }
fails "$pgshell" call run '(' - < small
[ "$(ls tmp | wc -l | tr -dc 0-9)" = 1 ]

# Nothing is left in the buffer.
[ "$(query 'select count(*) from pgshell_buffer')" = 0 ]
if grep -qiE 'statement: *(copy|declare|fetch)' log; then echo 'client COPY or a cursor was used' >&2; exit 1; fi
echo OK
