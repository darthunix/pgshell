-- The server side of pgshell, installed by `pgshell init`: moves data between the
-- server's filesystem and programs and the table pgshell_buffer, from which pgshell
-- takes it chunk by chunk. It is COPY ... FROM/TO PROGRAM that touches the files. COPY
-- runs entirely on the server, so this works even over a protocol that offers no COPY
-- to the client.
--
-- COPY ... PROGRAM needs the pg_execute_server_program role, or superuser. The path
-- and the command are passed to /bin/sh on the server, so grant that role only to
-- roles you trust. Anyone may execute the functions themselves, but they run with the
-- caller's rights, and COPY ... PROGRAM checks those.
--
-- Depends on perl on the server for the hex <-> bytes conversion.
--
-- Each function sets client_min_messages = warning for its own run, so that notices,
-- which a psql wrapper may mix into the result, do not corrupt it, and
-- standard_conforming_strings = on, which the literals below rely on.

-- No notice that the table exists, nor Greengage's about the distribution key.
SET LOCAL client_min_messages = warning;

-- Data in transit: the chunks of one transfer share an id. Unlogged, as it is only
-- temporary; not a temp table, as pgshell reads it from another session.
CREATE UNLOGGED TABLE IF NOT EXISTS pgshell_buffer (
  id text, n int, data bytea NOT NULL, PRIMARY KEY (id, n)
);

-- Shell-quote a string into one POSIX single-quoted word, so a path can hold
-- spaces or quotes and still cannot break out of the command.
CREATE OR REPLACE FUNCTION pgshell_shell_quote(s text) RETURNS text
  LANGUAGE sql IMMUTABLE AS
$$ SELECT '''' || replace(s, '''', '''\''''') || '''' $$;

-- A shell command that splits its stdin into rows of pgshell_buffer in COPY's format.
CREATE OR REPLACE FUNCTION pgshell_split(buf text, chunk int) RETURNS text
  LANGUAGE sql IMMUTABLE AS
$$ SELECT 'perl -e ''binmode STDIN; ($id, $size) = @ARGV; '
       || 'while ($r = read(STDIN, $b, $size)) '
       || '{ print $id, "\t", $n++, "\t\\\\x", unpack("H*", $b), "\n" or die $! } '
       || 'defined $r or die "read: $!\n"'' '
       || pgshell_shell_quote(buf) || ' ' || chunk $$;

-- Move the chunks of `buf` to the server file `path`, creating it or truncating it, and
-- return the number of bytes written.
CREATE OR REPLACE FUNCTION pgshell_write(buf text, path text) RETURNS bigint
  LANGUAGE plpgsql
  SET client_min_messages = warning
  SET standard_conforming_strings = on
AS
$$
DECLARE
  total bigint;
BEGIN
  IF buf IS NULL OR path IS NULL THEN
    RAISE EXCEPTION 'pgshell_write: arguments must not be null';
  END IF;
  -- One line of hex per chunk: it has no character COPY's text format would escape.
  EXECUTE format(
    'COPY (SELECT encode(data, ''hex'') FROM pgshell_buffer WHERE id = %L ORDER BY n) TO PROGRAM %L',
    buf,
    'perl -ne ''chomp; print pack("H*", $_) or die $!; END { close STDOUT or die $! }'' > '
      || pgshell_shell_quote(path)
  );
  SELECT coalesce(sum(length(data)), 0) INTO total FROM pgshell_buffer WHERE id = buf;
  DELETE FROM pgshell_buffer WHERE id = buf;
  RETURN total;
END;
$$;

-- Read the server file `path` into `buf` and return the number of chunks.
CREATE OR REPLACE FUNCTION pgshell_read(buf text, path text, chunk int) RETURNS bigint
  LANGUAGE plpgsql
  SET client_min_messages = warning
  SET standard_conforming_strings = on
AS
$$
BEGIN
  IF buf IS NULL OR path IS NULL OR coalesce(chunk, 0) <= 0 THEN
    RAISE EXCEPTION 'pgshell_read: arguments must not be null, chunk must be positive';
  END IF;
  EXECUTE format('COPY pgshell_buffer (id, n, data) FROM PROGRAM %L',
                 pgshell_split(buf, chunk) || ' < ' || pgshell_shell_quote(path));
  RETURN (SELECT count(*) FROM pgshell_buffer WHERE id = buf);
END;
$$;

-- Run `command` with /bin/sh on the server, feeding it the chunks of `buf` as standard
-- input. Replace them with its standard output and return the number of chunks. Standard
-- error is left to the server log; add `2>&1` to the command to capture it too. The
-- command fails the call if it exits non-zero.
CREATE OR REPLACE FUNCTION pgshell_run(buf text, command text, chunk int) RETURNS bigint
  LANGUAGE plpgsql
  SET client_min_messages = warning
  SET standard_conforming_strings = on
AS
$$
DECLARE
  file text;
  feed text := '/dev/null';
  cleanup text := '';
BEGIN
  IF buf IS NULL OR command IS NULL OR coalesce(chunk, 0) <= 0 THEN
    RAISE EXCEPTION 'pgshell_run: arguments must not be null, chunk must be positive';
  END IF;
  -- shortcut: the input file is left behind if writing it fails (e.g. the disk is full)
  -- or the command has a syntax error, as only the shell line below removes it; add a
  -- separate cleanup on error if that becomes a problem.
  IF EXISTS (SELECT 1 FROM pgshell_buffer WHERE id = buf) THEN
    -- The name comes back through the buffer too, under an id of its own.
    EXECUTE format('COPY pgshell_buffer (id, n, data) FROM PROGRAM %L',
                   'mktemp | ' || pgshell_split(buf || '-file', 65536));
    SELECT rtrim(convert_from(data, 'UTF8'), E'\n') INTO STRICT file
      FROM pgshell_buffer WHERE id = buf || '-file';
    DELETE FROM pgshell_buffer WHERE id = buf || '-file';
    PERFORM pgshell_write(buf, file);
    feed := pgshell_shell_quote(file);
    cleanup := ' ' || feed;
  END IF;
  -- Capture stdout through a temp file, not a pipe, so that `exit $st` reports the
  -- command's own status; COPY then fails the call if it is non-zero. The newline before
  -- the closing parenthesis ends a comment the command may end with.
  EXECUTE format('COPY pgshell_buffer (id, n, data) FROM PROGRAM %L',
    'o=$(mktemp) || exit; ( ' || command || E'\n) < ' || feed || ' > "$o"; st=$?; '
      || pgshell_split(buf, chunk) || ' < "$o" || st=1; rm -f "$o"' || cleanup || '; exit $st');
  RETURN (SELECT count(*) FROM pgshell_buffer WHERE id = buf);
END;
$$;

-- The functions below are for use in SQL: they take and return whole bytea values, so
-- they hold the data in memory; keep it under 512 MB, as its hex must fit into 1 GB.

CREATE OR REPLACE FUNCTION pgshell_new_id() RETURNS text
  LANGUAGE sql VOLATILE AS
$$ SELECT md5(random()::text || clock_timestamp()::text || pg_backend_pid()::text) $$;

-- Take the chunks of `buf` out of the table as one value.
CREATE OR REPLACE FUNCTION pgshell_take(buf text) RETURNS bytea
  LANGUAGE plpgsql AS
$$
DECLARE
  result bytea;
BEGIN
  SELECT coalesce(string_agg(data, ''::bytea ORDER BY n), ''::bytea) INTO result
    FROM pgshell_buffer WHERE id = buf;
  DELETE FROM pgshell_buffer WHERE id = buf;
  RETURN result;
END;
$$;

-- Write `data` to the server file `path` and return the number of bytes written.
CREATE OR REPLACE FUNCTION upload(path text, data bytea) RETURNS bigint
  LANGUAGE plpgsql AS
$$
DECLARE
  buf text := pgshell_new_id();
BEGIN
  INSERT INTO pgshell_buffer VALUES (buf, 0, data);
  RETURN pgshell_write(buf, path);
END;
$$;

-- Return the content of the server file `path`.
CREATE OR REPLACE FUNCTION download(path text) RETURNS bytea
  LANGUAGE plpgsql AS
$$
DECLARE
  buf text := pgshell_new_id();
BEGIN
  PERFORM pgshell_read(buf, path, 1048576);
  RETURN pgshell_take(buf);
END;
$$;

-- Run `command` on the server, with `input` as its standard input if given, and return
-- its standard output.
CREATE OR REPLACE FUNCTION run(command text, input bytea DEFAULT NULL) RETURNS bytea
  LANGUAGE plpgsql AS
$$
DECLARE
  buf text := pgshell_new_id();
BEGIN
  IF input IS NOT NULL THEN
    INSERT INTO pgshell_buffer VALUES (buf, 0, input);
  END IF;
  PERFORM pgshell_run(buf, command, 1048576);
  RETURN pgshell_take(buf);
END;
$$;

-- The server side of `pgshell stream`: a command that keeps running between queries. A
-- daemon on the server owns it, and the queries talk to the daemon through a socket in a
-- private directory. The session that has started the command remembers the directory.

-- Start `command` for the session's stream `id`, with queues of 2 * `chunk` bytes.
CREATE OR REPLACE FUNCTION pgshell_stream_start(id text, command text, chunk int) RETURNS text
  LANGUAGE plpgsql
  SET client_min_messages = warning
  SET standard_conforming_strings = on
AS
$$
DECLARE
  daemon constant text := $perl$
use strict; use warnings; use Errno; use IO::Handle; use POSIX (); use Socket;

# Seconds without a request until the command is stopped, and from TERM to KILL.
my ($lease, $grace) = (30, 5);
my ($backend, $size, $command) = @ARGV;
my $limit = 2 * $size;

# A clock that is never set. Some systems have Time::HiRes in a package of its own; without
# it, times() is such a clock on Linux.
my $hires = eval { require Time::HiRes; Time::HiRes::clock_gettime(Time::HiRes::CLOCK_MONOTONIC()) };
sub now {
  $hires ? Time::HiRes::clock_gettime(Time::HiRes::CLOCK_MONOTONIC())
         : (POSIX::times())[0] / POSIX::sysconf(POSIX::_SC_CLK_TCK())
}
sub min { $_[0] < $_[1] ? $_[0] : $_[1] }

# The daemon must not keep the files and the sockets of the backend open.
my @fds = 3 .. 255;
if (opendir my $dir, '/dev/fd') { @fds = grep { /^\d+$/ && $_ > 2 } readdir $dir }
POSIX::close($_) for @fds;

my $cwd = POSIX::getcwd();
chomp(my $dir = `mktemp -d`);
-d $dir or print("error mktemp -d failed\n"), exit;
sub clean { unlink "$dir/s"; rmdir $dir }
sub fail { my $e = "$_[0]: $!"; clean(); print "error $e\n"; exit }
# A relative path, as the length of a socket's name is limited.
my $listen;
socket($listen, AF_UNIX, SOCK_STREAM, 0) && chdir($dir) && bind($listen, pack_sockaddr_un('s'))
  && listen($listen, 5) && chdir($cwd) or fail("cannot create a socket in '$dir'");
pipe(my $ready, my $started) or fail('pipe');
defined(my $daemon = fork) or fail('fork');
if ($daemon) {
  # The end of file comes when the command has been started; before it, an error.
  close $started;
  my $error = join '', <$ready>;
  kill 'TERM', $daemon if $error;
  $dir =~ s/\\/\\\\/g;
  print $error ? "error $error\n" : "ok $dir\n";
  exit;
}

POSIX::setsid();
$0 = 'pgshell stream' if $^O eq 'linux';   # macOS would show the environment after it
open STDIN, '<', '/dev/null'; open STDOUT, '>', '/dev/null'; open STDERR, '>', '/dev/null';
# Adopt what the command leaves behind: prctl(PR_SET_CHILD_SUBREAPER). Otherwise process 1
# does, in a container often the postmaster, and it takes a killed unknown child for a crash
# of a backend and restarts the whole server.
my %prctl = (x86_64 => 157, aarch64 => 167, riscv64 => 167, ppc64le => 171, s390x => 172);
my $prctl = $^O eq 'linux' && $prctl{(POSIX::uname())[4]};
syscall $prctl, 36, 1, 0, 0, 0 if $prctl;
unless (pipe(my $in_r, my $in_w) && pipe(my $out_r, my $out_w) && pipe(my $err_r, my $err_w)
    && defined(my $child = fork)) {
  syswrite $started, "cannot start a process: $!";
  clean();
} elsif (!$child) {
  POSIX::setsid();
  $SIG{$_} = 'DEFAULT' for qw(INT TERM HUP);
  open(STDIN, '<&', $in_r) && open(STDOUT, '>&', $out_w) && open(STDERR, '>&', $err_w)
    && exec('/bin/sh', '-c', $command) or syswrite $started, "cannot start /bin/sh: $!";
  POSIX::_exit(127);
} else {
  close $_ for $in_r, $out_w, $err_w, $started;
  eval { serve($child, $in_w, $out_r, $err_r) };
  kill 'KILL', -$child if $@;
  clean();
}
exit 0;   # see above: any other code is a crash too

sub serve {
  my ($child, $in_w, @from) = @_;
  $_->blocking(0) for $in_w, @from;
  # The queues. The first `accepted` bytes of the input have gone through the first one.
  my ($in, $accepted, $eof) = ('', 0, 0);
  my @out = map { { from => $_, data => '', open => 1 } } @from;
  # The exit code, when TERM was sent, whether KILL was, and whether the group is gone.
  my ($status, $stopped, $killed, $gone) = (-1, 0, 0, 0);
  # The query that waits for an answer until $until, and what it can take.
  my ($conn, $until, $want, @room);
  my ($seen, $told, $turn, $nap, $signal) = (now(), '', 0, 0.01, 0);

  my $end_input = sub {
    close $in_w if $in_w;
    ($in, $in_w) = '';
  };
  my $stop = sub {
    return if $stopped;
    $stopped = now();
    $end_input->();
    kill 'TERM', -$child;
  };
  $SIG{$_} = sub { $signal = 1 } for qw(INT TERM HUP);
  $SIG{PIPE} = 'IGNORE';
  $SIG{CHLD} = sub {};   # interrupts select

  while (1) {
    my $now = now();
    while ((my $pid = waitpid -1, POSIX::WNOHANG()) > 0) {
      $status = $? & 127 ? 128 + ($? & 127) : $? >> 8 if $pid == $child;
    }
    # Once the group is gone, its number may be given to another one.
    $gone ||= $status >= 0 && !kill(0, -$child) && $!{ESRCH};
    # Only its own session can control the command, so without the backend nobody can.
    my $orphan = !kill 0, $backend;
    $stop->() if $signal || $orphan || $now - $seen >= $lease;
    if ($stopped) {
      $_->{data} = '' for @out;
      if (!$gone && !$killed && $now - $stopped >= $grace) {
        kill 'KILL', -$child;
        ($killed, $nap) = (1, 0.01);
      }
      # The client gets some time to learn the result.
      return if ($gone || $now - $stopped >= 2 * $grace) && ($orphan || $now - $seen >= $grace);
    }

    if ($conn) {
      my $room = $in_w ? $limit - length $in : -1;
      my $state = sub {
        join ' ', $status, map({ $_->{open} || $_->{data} ne '' ? 0 : 1 } @out),
          !$stopped ? 0 : $gone ? 2 : 1
      };
      if ($now >= $until || $state->() ne $told || $want && $room > 0
          || grep { $room[$_] && $out[$_]{data} ne '' } 0, 1) {
        my ($left, @part) = $size;
        # Each stream is the first in its turn.
        for my $i ($turn, 1 - $turn) {
          my $n = min($left, min($room[$i], length $out[$i]{data}));
          $part[$i] = unpack 'H*', substr $out[$i]{data}, 0, $n, '';
          $left -= $n;
        }
        $turn = 1 - $turn;
        $told = $state->();
        print $conn "$accepted $room $told\t\\\\x$part[0]\t\\\\x$part[1]\n";
        close $conn;
        undef $conn;
        return if $told =~ / 2$/ || $told =~ /^\d+ 1 1 0$/;
      }
    }

    $end_input->() if $eof && $in eq '';
    my ($r, $w) = ('', '');
    vec($r, fileno $listen, 1) = 1;
    $_->{open} && length $_->{data} < $limit and vec($r, fileno $_->{from}, 1) = 1 for @out;
    vec($w, fileno $in_w, 1) = 1 if $in_w && $in ne '';
    # A signal that comes just before select does not interrupt it, hence the short naps
    # after any activity.
    my $wait = $conn && $until - $now < $nap ? $until - $now : $nap;
    if (select($r, $w, undef, $wait > 0 ? $wait : 0) <= 0) {
      $nap = min(2 * $nap, 1);
      next;
    }
    $nap = 0.01;

    for (@out) {
      next unless $_->{open} && vec($r, fileno $_->{from}, 1);
      my $n = sysread $_->{from}, $_->{data}, $limit - length $_->{data}, length $_->{data};
      next if $n || !defined $n && ($!{EAGAIN} || $!{EINTR});
      close $_->{from};
      $_->{open} = 0;
    }
    if ($in_w && vec($w, fileno $in_w, 1)) {
      my $n = syswrite $in_w, $in;
      if (defined $n) {
        substr $in, 0, $n, '';
      } elsif (!$!{EAGAIN} && !$!{EINTR}) {
        $end_input->();   # the command reads no more
      }
    }

    if (vec($r, fileno $listen, 1) && accept(my $new, $listen)) {
      # The other side is a short script, but a stuck one must not stop us for long.
      setsockopt $new, SOL_SOCKET, $_, pack('l!l!', 5, 0) for SO_RCVTIMEO, SO_SNDTIMEO;
      read $new, my $text, $size + 200;
      my ($head, $data) = split /\n/, $text, 2;
      my ($pid, $verb, @arg) = split ' ', $head;
      if ($pid != $backend) {
        print $new "error the stream belongs to another session\t\\\\x\t\\\\x\n";
        next;
      }
      $seen = now();
      if ($verb eq 'in') {
        next if length $data != $arg[0];
        my $n = $in_w ? min($limit - length $in, length $data) : length $data;
        $in .= substr $data, 0, $n if $in_w;
        $accepted += $n;
      } else {
        $stop->() if $verb eq 'stop';
        $conn = $new;
        (@room[0, 1], $want, my $end, my $ms) = $verb eq 'stop' ? (0, 0, 0, 0, @arg) : @arg;
        $eof ||= $end;
        $until = $seen + $ms / 1000;
      }
    }
  }
}
$perl$;
  answer text;
BEGIN
  IF id IS NULL OR command IS NULL OR coalesce(chunk, 0) <= 0 THEN
    RAISE EXCEPTION 'pgshell_stream_start: arguments must not be null, chunk must be positive';
  END IF;
  -- Holds the answer to one query. The commit empties it in place, so it does not grow.
  CREATE TEMP TABLE IF NOT EXISTS pgshell_stream_answer (head text, stdout bytea, stderr bytea)
    ON COMMIT DELETE ROWS;
  DELETE FROM pg_temp.pgshell_stream_answer;
  EXECUTE format('COPY pg_temp.pgshell_stream_answer (head) FROM PROGRAM %L',
    -- A cancelled query signals its processes, but only the daemon can clean up after itself.
    'trap "" INT TERM HUP; exec perl -e ' || pgshell_shell_quote(daemon) || ' '
      || pg_backend_pid() || ' ' || chunk || ' ' || pgshell_shell_quote(command));
  SELECT head INTO answer FROM pg_temp.pgshell_stream_answer;
  IF answer IS NULL OR answer NOT LIKE 'ok %' THEN
    RAISE EXCEPTION 'pgshell_stream_start: %', coalesce(substr(answer, 7), 'no answer');
  END IF;
  PERFORM set_config('pgshell.stream', id || ' ' || substr(answer, 4), false);
  RETURN 'ok';
EXCEPTION WHEN external_routine_exception THEN
  -- The message holds the whole script. No perl is the usual cause.
  GET STACKED DIAGNOSTICS answer = PG_EXCEPTION_DETAIL;
  RAISE EXCEPTION 'pgshell_stream_start: cannot run perl on the server: %', answer;
END;
$$;

-- Pass `input` (base64) to the session's stream `id`, then ask it for news. The request is
-- `poll <room for stdout> <room for stderr> <1 if there is more input> <1 if there will be
-- none> <milliseconds to wait for news>`, or `stop <milliseconds>` to stop the command.
-- The answer is `<bytes of input accepted so far> <room for more, -1 if closed> <exit code or
-- -1> <1 after the end of stdout> <the same for stderr> <1 if being stopped, 2 if stopped>
-- <stdout> <stderr>`, the last two as `<base64>|<length>`.
CREATE OR REPLACE FUNCTION pgshell_stream(id text, input text, request text) RETURNS text
  LANGUAGE plpgsql
  SET client_min_messages = warning
  SET standard_conforming_strings = on
AS
$$
DECLARE
  relay constant text := $perl$
my ($dir, $request) = @ARGV;
alarm 30;
my $data = '';
if ($request =~ / in$/) {
  chomp($data = <STDIN>);
  $data = pack 'H*', $data;
  $request .= ' ' . length $data;
}
my $s;
if (socket($s, AF_UNIX, SOCK_STREAM, 0) && chdir($dir) && connect($s, pack_sockaddr_un('s'))) {
  select $s;
  $| = 1;
  print "$request\n$data";
  shutdown $s, 1;
  print STDOUT $_ while <$s>;
} else {
  print "error the command is not running any more\t\\\\x\t\\\\x\n";
}
$perl$;
  stream text := current_setting('pgshell.stream');
  program text;
  answer record;
  reason text;
BEGIN
  IF strpos(stream, id || ' ') IS DISTINCT FROM 1 THEN
    RAISE EXCEPTION 'pgshell_stream: this session has not started the stream %', id;
  END IF;
  program := 'exec perl -MSocket -e ' || pgshell_shell_quote(relay) || ' '
    || pgshell_shell_quote(substr(stream, length(id) + 2)) || ' ';
  -- Through stdin: the arguments of a program are visible to all users of the server.
  IF input <> '' THEN
    EXECUTE format('COPY (SELECT encode(decode(%L, ''base64''), ''hex'')) TO PROGRAM %L',
                   input, program || pgshell_shell_quote(pg_backend_pid() || ' in'));
  END IF;
  -- Not empty after another call in the same transaction.
  DELETE FROM pg_temp.pgshell_stream_answer;
  EXECUTE format('COPY pg_temp.pgshell_stream_answer FROM PROGRAM %L',
                 program || pgshell_shell_quote(pg_backend_pid() || ' ' || request));
  SELECT * INTO answer FROM pg_temp.pgshell_stream_answer;
  IF answer.head IS NULL OR answer.head LIKE 'error %' THEN
    RAISE EXCEPTION 'pgshell_stream: %', coalesce(substr(answer.head, 7), 'no answer');
  END IF;
  RETURN answer.head
    || ' ' || replace(encode(answer.stdout, 'base64'), chr(10), '') || '|' || length(answer.stdout)
    || ' ' || replace(encode(answer.stderr, 'base64'), chr(10), '') || '|' || length(answer.stderr);
EXCEPTION WHEN external_routine_exception THEN
  -- The message holds the whole script, e.g. after Ctrl+C.
  GET STACKED DIAGNOSTICS reason = PG_EXCEPTION_DETAIL;
  RAISE EXCEPTION 'pgshell_stream: %', reason;
END;
$$;
