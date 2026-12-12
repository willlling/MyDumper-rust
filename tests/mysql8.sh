#!/usr/bin/env bash
set -euo pipefail

# Only connect to the random loopback port published by our own container.
work=$(mktemp -d)
server=
stop_server() {
    if [[ -n "$server" ]]; then
        docker rm -f "$server" >/dev/null
        server=
    fi
}
trap 'stop_server; rm -rf "$work"' EXIT
export HOME="$work" MYSQL_TEST_LOGIN_FILE="$work/.mylogin.cnf"
unset MYSQL_PWD
mysql_config_editor set --login-path=ci --user=root
mysql --version
mydumper --version
loader=target/debug/myloader-rs
start_server() {
    stop_server
    server=$(docker run -d --rm -e MYSQL_ALLOW_EMPTY_PASSWORD=yes -e MYSQL_ROOT_HOST=% \
        -p 127.0.0.1::3306 mysql:8.0)
    port=$(docker port "$server" 3306/tcp | sed -n 's/^127\.0\.0\.1://p')
    [[ "$port" =~ ^[0-9]+$ ]]
    client=(mysql --no-defaults --login-path=ci --protocol=TCP -h127.0.0.1 -P"$port" --default-character-set=utf8mb4 -BN)
    execute=(--execute --port "$port" --login-path ci)
    for _ in {1..90}; do
        if sql 'SELECT VERSION()' 2>/dev/null | grep '^8\.0\.'; then return; fi
        sleep 1
    done
    echo "MySQL failed to start" >&2
    exit 1
}
sql() { "${client[@]}" -e "$1"; }
expect_failure() {
    if "$@" 2>"$work/error"; then echo "Expected failure" >&2; exit 1; fi
    grep -F "$expected_error" "$work/error"
}

dump=$work/plain
cp -R fixtures/shop "$dump"
rm "$dump/metadata"
echo 'CREATE TABLE notes (id INT PRIMARY KEY, body VARCHAR(80) NULL) ENGINE=InnoDB;' > "$dump/shop.notes-schema.sql"
printf '%s\n' "INSERT INTO notes VALUES (1,NULL),(2,'茶🌱');" > "$dump/shop.notes.2.sql"
printf '%s\n' "INSERT INTO notes VALUES (3,'a''b\\\\c\\n');" > "$dump/shop.notes.10.sql"

verify() {
    sql "SELECT table_name,column_name,column_type,is_nullable,IF(column_key='', '-', column_key)
         FROM information_schema.columns WHERE table_schema='shop'
         ORDER BY table_name,ordinal_position;
         SELECT COUNT(*) FROM shop.items;
         SELECT * FROM shop.items ORDER BY id;
         SELECT COUNT(*) FROM shop.notes;
         SELECT id,HEX(body) FROM shop.notes ORDER BY id" | tee "$work/actual"
    diff -u tests/mysql8.expected "$work/actual"
}

for mode in plain parallel gzip zstd upstream; do
    echo "Testing $mode"
    input=$dump
    threads=()
    if [[ $mode != plain ]]; then threads=(--threads 2); fi
    case "$mode" in
        gzip|zstd)
            input=$work/$mode
            cp -R "$dump" "$input"
            if [[ $mode == gzip ]]; then gzip "$input"/*.sql; else zstd -q --rm "$input"/*.sql; fi ;;
        upstream)
            # Dump the preceding verified server, then replace it before loading.
            input=$work/upstream
            mydumper -h 127.0.0.1 -P "$port" -u root -B shop --format=INSERT -o "$input"
            ls -1 "$input" ;;
    esac
    start_server
    "$loader" "$input"
    "$loader" "$input" --dry-run
    [[ $(sql "SELECT COUNT(*) FROM information_schema.schemata WHERE schema_name='shop'") == 0 ]]
    "$loader" "$input" "${execute[@]}" "${threads[@]}"
    verify
    expected_error="refusing restore"
    expect_failure "$loader" "$input" "${execute[@]}"
done

start_server
echo 'INSERT INTO notes VALUES (1,NULL);' > "$dump/shop.notes.3.sql"
expected_error="shop.notes.3.sql: mysql failed"
expect_failure "$loader" "$dump" "${execute[@]}" --threads 2
[[ $(sql 'SELECT COUNT(*) FROM shop.notes') == 2 ]]
