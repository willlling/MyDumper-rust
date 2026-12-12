#!/usr/bin/env bash
# Disposable Ubuntu runner only. Never accept an external server or dump.
set -euo pipefail
umask 077
work=$(mktemp -d)
server=
stop() {
    if [[ -n $server ]]; then
        docker rm -f "$server" >/dev/null
        server=
    fi
}
trap 'stop; rm -rf "$work"' EXIT
export HOME="$work" MYSQL_TEST_LOGIN_FILE="$work/.mylogin.cnf"
unset MYSQL_PWD
loader=target/debug/myloader-rs
mysql --version
mydumper --version 2>&1 | grep -F '1.0.19'

# Use the same one-run secret for the disposable instances, never on argv.
password=$(openssl rand -hex 16)
printf '[mydumper]\npassword=%s\n' "$password" > "$work/source.cnf"
# Expect reads its own environment in Tcl.
# shellcheck disable=SC2016
DB_PASS="$password" expect -c '
    log_user 0
    spawn mysql_config_editor set --login-path=interop --user=root --password
    expect {
        "Enter password:" { send -- "$env(DB_PASS)\r" }
        timeout { exit 1 }
        eof { exit 1 }
    }
    expect eof
    exit [lindex [wait] 3]
'
sql() {
    mysql --no-defaults --login-path=interop --protocol=TCP -h127.0.0.1 -P"$port" \
        --default-character-set=utf8mb4 -BN -e "$1"
}
start() {
    stop
    server=$(MYSQL_ROOT_PASSWORD="$password" docker run -d --rm -e MYSQL_ROOT_PASSWORD \
        -e MYSQL_ROOT_HOST=% -p 127.0.0.1::3306 mysql:8.0)
    port=$(docker port "$server" 3306/tcp | sed -n 's/^127\.0\.0\.1://p')
    [[ $port =~ ^[0-9]+$ ]]
    for _ in {1..90}; do
        if sql 'SELECT VERSION()' 2>/dev/null | grep '^8\.0\.'; then return; fi
        sleep 1
    done
    echo 'MySQL 8 startup failed' >&2
    exit 1
}
snapshot() {
    local output=$1
    sql "SHOW CREATE DATABASE interop; SHOW FULL TABLES FROM interop;
         SHOW CREATE TABLE interop.notes; SHOW CREATE TABLE interop.vacant;
         SHOW CREATE TABLE interop.segments;
         SELECT 'notes',COUNT(*) FROM interop.notes;
         SELECT 'vacant',COUNT(*) FROM interop.vacant;
         SELECT 'segments',COUNT(*) FROM interop.segments;" | tee "$output.schema"
    sql "SELECT id,HEX(body),HEX(payload) FROM interop.notes ORDER BY id;
         SELECT id,HEX(label) FROM interop.segments ORDER BY id;" > "$output.rows"
    [[ $(wc -l < "$output.rows") -eq 8195 ]]
    sha256sum "$output.rows"
}

start
sql "CREATE DATABASE interop CHARACTER SET utf8mb4;
     CREATE TABLE interop.notes (
        id INT PRIMARY KEY, body VARCHAR(128), payload BLOB, KEY by_body(body)
     ) ENGINE=InnoDB;
     INSERT INTO interop.notes VALUES
        (1,NULL,NULL),(2,'',X''),
        (3,CONCAT('茶🌱',CHAR(10),'O''Reilly',CHAR(34,92,13,10),'end'),X'00FF275C0A801A');
     CREATE TABLE interop.vacant LIKE interop.notes;
     CREATE TABLE interop.segments (id INT PRIMARY KEY,label VARCHAR(32) NOT NULL) ENGINE=InnoDB;
     SET SESSION cte_max_recursion_depth=10000;
     INSERT INTO interop.segments WITH RECURSIVE seq(n) AS
        (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<8192)
        SELECT n,CONCAT('条目-',n) FROM seq;
     ANALYZE TABLE interop.segments;"
snapshot "$work/source"
for mode in plain gzip; do
    dump=$work/$mode
    options=()
    if [[ $mode == gzip ]]; then options+=(--compress=gzip); fi
    echo "Exporting $mode"
    mydumper --defaults-file="$work/source.cnf" -h 127.0.0.1 -P "$port" -u root -B interop \
        --format=INSERT --hex-blob --rows=1024 "${options[@]}" -o "$dump"
    grep -E '^# (Started|Finished) dump at:|^rows = ' "$dump/metadata"
    grep -q '^# Finished dump at:' "$dump/metadata"
    chunks=("$dump"/interop.segments.[0-9]*.sql*)
    echo "$mode segments chunks: ${#chunks[@]}"
    [[ ${#chunks[@]} -gt 1 ]]
    if [[ $mode == gzip ]]; then gzip -t "$dump"/interop.segments.*.sql.gz; fi
    "$loader" "$dump" --dry-run
done

reject() {
    local expected=$1
    shift
    if "$@" > "$work/error" 2>&1; then
        echo "Expected rejection: $expected" >&2
        exit 1
    fi
    grep -F "$expected" "$work/error"
}

for mode in plain gzip; do
    start
    dump=$work/$mode
    execute=(--execute --port "$port" --login-path interop --threads 2)
    if [[ $mode == plain ]]; then
        bad=$work/bad
        cp -R "$dump" "$bad"
        for file in metadata.partial interop.notes-schema-view.sql interop.notes-schema-triggers.sql \
                    interop-schema-post.sql interop.notes.00000.dat interop.notes.00000.00001.sql; do
            touch "$bad/$file"
            reject "unsupported or invalid file: \"$file\"" "$loader" "$bad" --dry-run
            reject "unsupported or invalid file: \"$file\"" "$loader" "$bad" "${execute[@]}"
            rm "$bad/$file"
        done
        sed '/^# Finished dump at:/d' "$dump/metadata" > "$bad/metadata"
        reject 'metadata: unfinished dump' "$loader" "$bad" "${execute[@]}"
        [[ $(sql "SELECT COUNT(*) FROM information_schema.schemata WHERE schema_name='interop'") == 0 ]]
    fi
    "$loader" "$dump" "${execute[@]}"
    snapshot "$work/$mode-restored"
    diff -u "$work/source.schema" "$work/$mode-restored.schema"
    cmp "$work/source.rows" "$work/$mode-restored.rows"
    reject 'instance has visible user databases' "$loader" "$dump" "${execute[@]}"
    echo "$mode: all schemas and 8195 rows matched"
done
