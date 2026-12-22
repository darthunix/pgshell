#!/usr/bin/env bash
# Прогон pgfile на временном кластере PostgreSQL (только unix-сокет).
set -euo pipefail
pgfile=${1:?нужен абсолютный путь к программе}
dir=$(mktemp -d)
trap 'pg_ctl -D "$dir/db" -m immediate stop >/dev/null 2>&1 || true; rm -rf "$dir"' EXIT
cd "$dir"
initdb -D db -U postgres -A trust -E UTF8 --no-locale >/dev/null
pg_ctl -D db -w -l log -o "-c listen_addresses='' -k '$dir' -c log_statement=all" start >/dev/null
unset PGSERVICE PGOPTIONS PGHOSTADDR
unset PGHOST PGPORT PGUSER PGDATABASE
# Путь с пробелом и имя базы в конце: проверяем, что команда разбирается целиком.
mkdir 'my bin'
ln -s "$(command -v psql)" 'my bin/psql'
export PGFILE_PSQL="'$dir/my bin/psql' -h '$dir' -p 5432 -U postgres postgres"
query() { psql -XAt -h "$dir" -p 5432 -U postgres postgres -c "$1"; }

fails() { if "$@" >/dev/null 2>&1; then echo "ожидалась ошибка: $*" >&2; exit 1; fi; }
count() { query "select count(*) from files where $1"; }

"$pgfile" init files
: > empty
printf 'a\0\n\\.\n\r\377' > small
head -c 3000 /dev/urandom > exact
head -c 5000001 /dev/urandom > big
weird=$'it\'s "имя"\t\\.\n$x'
cp small "$weird"
for f in empty small exact big "$weird"; do
  "$pgfile" put files "$f" 1000
  "$pgfile" get files "$f" out
  cmp "$f" out
  rm out
done
[ "$(count "name = 'exact'")" = 3 ]
[ "$(count "name = 'big'")" = 5001 ]
[ "$(count "name = 'big' and n < 5000 and length(data) <> 1000")" = 0 ]

cp big default; "$pgfile" put files default
[ "$(count "name = 'default'")" = 5 ]

# Функции на сервере. Первый файл намеренно без точки с запятой в конце.
echo 'create function size(data bytea) returns int language sql as $$ select length(data) $$' > size.sql
cat > fn.sql <<'SQL'
create function digest(data bytea) returns text language sql as $$ select md5(data) $$;
create function head(data bytea, len int, note text) returns table (part bytea, info text)
  language plpgsql as $$ begin return query select substr(data, 1, len), note; end $$;
revoke execute on function digest(bytea) from public;
SQL
"$pgfile" def size.sql
"$pgfile" def fn.sql
[ "$("$pgfile" call files big size)" = 5000001 ]
[ "$("$pgfile" call files empty public.size)" = 0 ]
[ "$("$pgfile" call files big digest)" = "$(openssl md5 < big | sed 's/.* //')" ]
[ "$("$pgfile" call files "$weird" head 3 "it's")" = "\\x61000a|it's" ]
query "create role guest login; grant select on files to guest" >/dev/null
guest=${PGFILE_PSQL/-U postgres/-U guest}
[ "$(PGFILE_PSQL=$guest "$pgfile" call files big size)" = 5000001 ]
PGFILE_PSQL=$guest fails "$pgfile" call files big digest
fails "$pgfile" call files nofile size
fails "$pgfile" call files big nofunc
fails "$pgfile" call files big 'size(null);drop table files;--'
# Аргумент - берётся из stdin как bytea, в том числе длиннее предела на аргументы.
cat > stdin.sql <<'SQL'
create function mix(data bytea, extra bytea, note text) returns text
  language sql as $$ select length(data) || ' ' || md5(extra) || ' ' || note $$;
SQL
"$pgfile" def stdin.sql
for f in empty small big; do
  [ "$("$pgfile" call files exact mix - "it's" < "$f")" = "3000 $(openssl md5 < "$f" | sed 's/.* //') it's" ]
done
fails "$pgfile" call files exact mix - - < small

# Ошибка в середине SQL-файла откатывает его целиком.
echo 'create function half(data bytea) returns int language sql as $$ select 1 $$; oops;' > bad.sql
fails "$pgfile" def bad.sql
fails "$pgfile" def nofile.sql
[ "$(query "select count(*) from pg_proc where proname = 'half'")" = 0 ]

# Конфликт на четвёртом чанке откатывает первые три.
cp exact part; cat small >> part
query "insert into files values ('part', 3, '')" >/dev/null
fails "$pgfile" put files part 1000
[ "$(count "name = 'part'")" = 1 ]
fails "$pgfile" get files part out       # чанков 0-2 нет

# Ошибки не оставляют следов ни в таблице, ни на диске.
before=$(count true)
mkdir somedir
fails "$pgfile" put files big            # уже загружен
fails "$pgfile" put files nofile
fails "$pgfile" put files somedir        # ошибка чтения
fails "$pgfile" put files small 0
fails "$pgfile" put 'files;drop table files' small
fails "$pgfile" get files nofile out
fails "$pgfile" get nosuchtable big out
fails "$pgfile" get files small big      # OUT существует
PGOPTIONS='-c bytea_output=escape' fails "$pgfile" get files big out
PGFILE_PSQL=false fails "$pgfile" get files big out
PGFILE_PSQL=false fails "$pgfile" put files small
[ "$(count true)" = "$before" ]
[ ! -e out ] && [ ! -e out.part ]
if grep -qiE 'statement: *(copy|declare|fetch)' log; then echo 'использован COPY или курсор' >&2; exit 1; fi
grep -q 'statement: insert into files' log
echo OK
