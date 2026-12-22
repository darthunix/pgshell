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
