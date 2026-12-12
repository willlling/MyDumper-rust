#!/usr/bin/env bash
set -euo pipefail

# Only connect to the random loopback port published by our own container.
work=$(mktemp -d)
server=
source_server=
stop_server() {
    if [[ -n "$server" ]]; then
        docker rm -f "$server" >/dev/null
        server=
    fi
}
trap 'stop_server; if [[ -n "$source_server" ]]; then docker rm -f "$source_server" >/dev/null; fi; rm -rf "$work"' EXIT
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

echo "Testing native MySQL 8 round trip"
native=$work/native
sql "CREATE TABLE shop.empty_table (id INT PRIMARY KEY) ENGINE=InnoDB;
     CREATE TABLE shop.samples (
         id BIGINT UNSIGNED PRIMARY KEY, amount DECIMAL(30,8), payload BLOB, label TEXT
     ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
     INSERT INTO shop.samples VALUES
        (0,NULL,NULL,''),
        (1,-1234567890123456789.01234567,X'00FF275C0A','茶🌱'),
        (18446744073709551615,0.00000001,X'',NULL);"

snapshot() {
    sql "SHOW CREATE DATABASE shop; SHOW TABLES FROM shop;
         SHOW CREATE TABLE shop.items; SELECT id,HEX(name) FROM shop.items ORDER BY id;
         SHOW CREATE TABLE shop.notes; SELECT id,HEX(body) FROM shop.notes ORDER BY id;
         SHOW CREATE TABLE shop.samples;
         SELECT id,amount,HEX(payload),HEX(label) FROM shop.samples ORDER BY id;
         SHOW CREATE TABLE shop.empty_table; SELECT COUNT(*) FROM shop.empty_table;"
}
snapshot | tee "$work/source"
export_native() {
    MYDUMPER_USER=root MYDUMPER_PASSWORD='' target/debug/mydumper-rs "$1" \
        --database shop --port "$port" --rows-per-file 2
}
export_native "$native"
[[ -f $native/shop.notes.00001.native.sql && -f $native/shop.samples.00001.native.sql ]]
"$loader" "$native" --dry-run
sql 'CREATE VIEW shop.unsupported AS SELECT id FROM shop.items'
expected_error='unsupported table'
expect_failure export_native "$work/partial"
[[ -f $work/partial/dump.partial && ! -f $work/partial/mydumper-rs.manifest ]]

# Keep both containers alive on distinct randomly published ports.
source_server=$server
server=
start_server
for fault in missing truncated changed partial; do
    bad=$work/$fault
    expected_error='native manifest or SHA-256 mismatch'
    if [[ $fault == partial ]]; then
        expected_error='dump.partial'
    else
        cp -R "$native" "$bad"
        file=$bad/shop.notes.00001.native.sql
        case "$fault" in
            missing) rm "$file" ;;
            truncated) truncate -s 5 "$file" ;;
            changed) printf 'x' | dd of="$file" conv=notrunc status=none ;;
        esac
    fi
    expect_failure "$loader" "$bad" "${execute[@]}"
    [[ $(sql "SELECT COUNT(*) FROM information_schema.schemata WHERE schema_name='shop'") == 0 ]]
    echo "$fault rejected with target schema absent"
done
"$loader" "$native" "${execute[@]}" --threads 2
snapshot | tee "$work/target"
diff -u "$work/source" "$work/target"
echo "Native schema and row comparison passed for all four tables"

start_server
echo 'INSERT INTO notes VALUES (1,NULL);' > "$dump/shop.notes.3.sql"
expected_error="shop.notes.3.sql: mysql failed"
expect_failure "$loader" "$dump" "${execute[@]}" --threads 2
[[ $(sql 'SELECT COUNT(*) FROM shop.notes') == 2 ]]
