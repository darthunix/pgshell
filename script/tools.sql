-- Move file content between a bytea value and the server's filesystem with
-- COPY ... FROM/TO PROGRAM. COPY runs entirely on the server, so these work even
-- over a protocol that offers no COPY to the client (the transport pgshell uses).
--
-- COPY ... PROGRAM needs the pg_execute_server_program role, or superuser. The
-- path and the command are passed to /bin/sh on the server, so grant that role only
-- to roles you trust. Anyone may execute the functions themselves, but they run with
-- the caller's rights, and COPY ... PROGRAM checks those.
--
-- Load with:  pgshell def script/tools.sql
-- Depends on perl on the server (for the hex <-> bytes conversion); the data is
-- carried as hex, which has no character COPY's text format would escape.
--
-- Each function sets client_min_messages = warning for its own run: it drops the
-- per-table NOTICE Greengage prints for a temp table without a DISTRIBUTED clause,
-- which a psql wrapper may mix into the result.

-- Shell-quote a string into one POSIX single-quoted word, so a path can hold
-- spaces or quotes and still cannot break out of the command.
CREATE OR REPLACE FUNCTION pgshell_shell_quote(s text) RETURNS text
  LANGUAGE sql IMMUTABLE AS
$$ SELECT '''' || replace(s, '''', '''\''''') || '''' $$;

-- Write `data` to the server file `path`, creating it or truncating it, and
-- return the number of bytes written.
CREATE OR REPLACE FUNCTION upload(path text, data bytea) RETURNS bigint
  LANGUAGE plpgsql
  SET client_min_messages = warning
AS
$$
BEGIN
  IF path IS NULL OR data IS NULL THEN
    RAISE EXCEPTION 'upload: path and data must not be null';
  END IF;
  -- encode(..,'hex') is one COPY field of [0-9a-f] with nothing COPY escapes; perl
  -- turns the hex (COPY's trailing newline included) back into the original bytes.
  -- shortcut: the whole value goes into the query string as a literal, so it is held
  -- in memory and bound by the 1 GB limit on a value; chunk it for larger files.
  EXECUTE format(
    'COPY (SELECT %L) TO PROGRAM %L',
    encode(data, 'hex'),
    'perl -0777 -ne ''$_ =~ s/\s//g; print pack("H*",$_)'' > ' || pgshell_shell_quote(path)
  );
  RETURN length(data);
END;
$$;

-- Read the server file `path` and return its bytes.
CREATE OR REPLACE FUNCTION download(path text) RETURNS bytea
  LANGUAGE plpgsql
  SET client_min_messages = warning
AS
$$
DECLARE
  result bytea;
BEGIN
  IF path IS NULL THEN
    RAISE EXCEPTION 'download: path must not be null';
  END IF;
  CREATE TEMP TABLE pgshell_download (hex text) ON COMMIT DROP;
  -- perl prints the file as one hex line; COPY reads it as rows, joined back below.
  -- It would take a directory for an empty file, hence the check.
  EXECUTE format('COPY pgshell_download FROM PROGRAM %L',
                 '[ ! -d ' || pgshell_shell_quote(path) || ' ] && '
                 'perl -0777 -ne ''print unpack("H*",$_)'' < ' || pgshell_shell_quote(path));
  -- Dynamic, so a cached plan never points at an earlier call's temp table.
  EXECUTE 'SELECT decode(coalesce(string_agg(hex, ''''), ''''), ''hex'') FROM pgshell_download'
    INTO result;
  DROP TABLE pgshell_download;
  RETURN result;
END;
$$;

-- Run `command` with /bin/sh on the server and return its standard output as bytea.
-- If `input` is given, it is fed to the command's standard input. Standard error is
-- left to the server log; add `2>&1` to the command to capture it too. The command
-- fails the call if it exits non-zero.
CREATE OR REPLACE FUNCTION run(command text, input bytea DEFAULT NULL) RETURNS bytea
  LANGUAGE plpgsql
  SET client_min_messages = warning
AS
$$
DECLARE
  result bytea;
  file text;
  feed text := '';
  cleanup text := '';
  wrapped text;
BEGIN
  IF command IS NULL THEN
    RAISE EXCEPTION 'run: command must not be null';
  END IF;
  CREATE TEMP TABLE pgshell_run (hex text) ON COMMIT DROP;
  -- Feed input through a temp file: the length of a shell command is limited.
  -- shortcut: the file is left behind if upload fails (e.g. the disk is full) or the
  -- command has a syntax error, as only the shell line below removes it; add a separate
  -- cleanup on error if that becomes a problem.
  IF input IS NOT NULL THEN
    EXECUTE 'COPY pgshell_run FROM PROGRAM ''mktemp''';
    EXECUTE 'SELECT hex FROM pgshell_run' INTO file;
    EXECUTE 'TRUNCATE pgshell_run';
    PERFORM upload(file, input);
    feed := ' < ' || pgshell_shell_quote(file);
    cleanup := ' ' || pgshell_shell_quote(file);
  END IF;
  -- Capture stdout through a temp file, not a trailing pipe, so `exit $st` reports the
  -- command's own status; COPY then fails the call if it is non-zero. The newline before
  -- the closing parenthesis ends a comment the command may end with.
  wrapped := 'o=$(mktemp); ( ' || command || E'\n)' || feed || ' > "$o"; st=$?; '
          || 'perl -0777 -ne ''print unpack("H*",$_)'' < "$o"; rm -f "$o"' || cleanup
          || '; exit $st';
  EXECUTE format('COPY pgshell_run FROM PROGRAM %L', wrapped);
  EXECUTE 'SELECT decode(coalesce(string_agg(hex, ''''), ''''), ''hex'') FROM pgshell_run'
    INTO result;
  DROP TABLE pgshell_run;
  RETURN result;
END;
$$;
