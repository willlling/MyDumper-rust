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
        -p 127.0.0.1::3306 mysql:8.0 "$@")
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

source tests/temporal.sh
source tests/charset.sh
start_server --default-time-zone=+09:00 --character-set-server=latin1
source_server=$server
temporal_port=$port
server=
start_server --default-time-zone=-07:00
charset_test "$temporal_port" "$port"
temporal_test "$temporal_port" "$port"
stop_server
docker rm -f "$source_server" >/dev/null
source_server=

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
        --database shop --port "$port" --rows-per-file 2 "${@:2}"
}
export_native "$native"
export_native "$native-gzip" --compress gzip
export_native "$native-zstd" --compress zstd
export_native "$native-split" --compress zstd --threads 2 --allow-global-read-lock --split-primary-key
[[ -f $native-split/shop.samples.100000.native.sql.zst ]]
[[ -f $native/shop.notes.00001.native.sql && -f $native/shop.samples.00001.native.sql ]]
"$loader" "$native" --dry-run
sql 'CREATE VIEW shop.unsupported AS SELECT id FROM shop.items'
expected_error='unsupported table'
expect_failure export_native "$work/partial"
[[ -f $work/partial/dump.partial && ! -f $work/partial/mydumper-rs.manifest ]]

# A separate synthetic database, with the two first tables large enough for
# the server to backpressure both streaming SELECTs. Only row 1 changes.
echo "Testing synchronized parallel export"
sql "CREATE DATABASE versions;
     CREATE TABLE versions.a (id INT PRIMARY KEY, rev INT NOT NULL, payload BLOB NOT NULL) ENGINE=InnoDB;
     SET SESSION cte_max_recursion_depth=10000;
     INSERT INTO versions.a WITH RECURSIVE seq(n) AS
       (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<8192)
       SELECT n,0,REPEAT(UNHEX(LPAD(HEX(n),4,'0')),1024) FROM seq;
     CREATE TABLE versions.b LIKE versions.a;
     INSERT INTO versions.b SELECT * FROM versions.a;
     CREATE TABLE versions.empty_table LIKE versions.a;
     CREATE TABLE versions.z LIKE versions.a;
     INSERT INTO versions.z SELECT * FROM versions.a WHERE id=1;
     CREATE USER 'reader'@'%';
     GRANT SELECT, TRIGGER, EVENT ON *.* TO 'reader'@'%';"
parallel_dump() {
    MYDUMPER_USER=reader MYDUMPER_PASSWORD='' target/debug/mydumper-rs "$1" \
        --database versions --port "$port" --rows-per-file 1024 "${@:2}" --threads 2 --allow-global-read-lock
}
advance="START TRANSACTION;
    UPDATE versions.a SET rev=rev+1 WHERE id=1;
    UPDATE versions.b SET rev=rev+1 WHERE id=1;
    UPDATE versions.z SET rev=rev+1 WHERE id=1;
    COMMIT;"
revision() { sql 'SELECT rev FROM versions.z'; }
check_abort() {
    [[ -f $1/dump.partial && ! -e $1/mydumper-rs.manifest ]]
    expected_error=dump.partial
    expect_failure "$loader" "$1" --dry-run
    timeout 8 "${client[@]}" -e "$advance"
    [[ $(sql "SELECT COUNT(*) FROM performance_schema.threads WHERE PROCESSLIST_USER='reader'") == 0 ]]
    echo "Aborted export rejected, no reader sessions, write committed at revision $(revision)"
}
expected_error='MySQL source operation failed'
expect_failure parallel_dump "$work/denied"
check_abort "$work/denied"
sql "GRANT RELOAD ON *.* TO 'reader'@'%'"

# Force FTWRL to wait for a table in use. Observe the blocker before
# launching the exporter and require it to fail while the query is active.
sql 'SELECT SLEEP(60) FROM versions.z' >/dev/null 2>&1 &
blocker=$!
deadline=$((SECONDS+10))
while :; do
    blocking_id=$(sql "SELECT PROCESSLIST_ID FROM performance_schema.threads
        WHERE PROCESSLIST_INFO='SELECT SLEEP(60) FROM versions.z' AND PROCESSLIST_STATE='User sleep'")
    if [[ $blocking_id =~ ^[0-9]+$ ]]; then break; fi
    (( SECONDS < deadline ))
done
started=$SECONDS
expected_error='error:'
expect_failure parallel_dump "$work/timeout"
elapsed=$((SECONDS-started))
(( elapsed >= 2 && elapsed <= 12 ))
echo "Lock wait aborted after $elapsed seconds"
sql "KILL CONNECTION $blocking_id"
wait "$blocker" || true
check_abort "$work/timeout"

# Observe distinct active reader sessions, not just concurrent TCP connections.
observe_scans() {
    local until_time=$((SECONDS+20))
    while (( SECONDS < until_time )); do
        scans=$(sql "SELECT PROCESSLIST_ID FROM performance_schema.threads
            WHERE PROCESSLIST_USER='reader' AND PROCESSLIST_COMMAND='Query'
            AND PROCESSLIST_INFO LIKE 'SELECT \`id\`,\`rev\`,\`payload\` FROM \`versions\`.%'")
        if [[ $(printf '%s\n' "$scans" | wc -w) == 2 ]]; then
            echo "Concurrent table scans on connection IDs $scans"
            return
        fi
        kill -0 "$export_pid"
    done
    return 1
}

parallel_dump "$work/killed" 2>"$work/killed.log" &
export_pid=$!
observe_scans
sql "KILL CONNECTION ${scans%%$'\n'*}"
if wait "$export_pid"; then echo "Lost reader accepted"; exit 1; fi
grep 'error:' "$work/killed.log"
check_abort "$work/killed"

source_server=$server
source_port=$port
source_client=("${client[@]}")
server=
for mode in plain gzip zstd; do
    echo "Testing concurrent snapshot with $mode"
    port=$source_port
    client=("${source_client[@]}")
    compression=()
    suffix=
    if [[ $mode != plain ]]; then compression=(--compress "$mode"); fi
    case $mode in
        gzip) suffix=.gz ;;
        zstd) suffix=.zst ;;
    esac
    parallel_dir=$work/consistent-$mode
    before=$(revision)
    while [[ ! -e $work/stop-$mode ]]; do sql "$advance"; done &
    writer=$!
    until (( $(revision) > before )); do kill -0 "$writer"; done
    parallel_dump "$parallel_dir" "${compression[@]}" >"$work/progress" &
    export_pid=$!
    observe_scans
    during=$(revision)
    while (( $(revision) <= during )); do kill -0 "$writer"; kill -0 "$export_pid"; done
    after=$(revision)
    [[ -f $parallel_dir/dump.partial ]]
    echo "Writer advanced from $during to $after while dump was incomplete"
    wait "$export_pid"
    touch "$work/stop-$mode"
    wait "$writer"
    cat "$work/progress"
    diff -u <(printf '%s\n' 'a: 8192 rows' 'b: 8192 rows' 'empty_table: 0 rows' 'z: 1 rows') "$work/progress"
    for table in a b; do [[ -f $parallel_dir/versions.$table.00007.native.sql$suffix ]]; done
    [[ ! -f $parallel_dir/versions.empty_table.00000.native.sql$suffix ]]
    "$loader" "$parallel_dir" --dry-run

    # Keep both containers alive on distinct randomly published ports.
    start_server
    expected_error=dump.partial
    expect_failure "$loader" "$work/killed" "${execute[@]}"
    [[ $(sql "SELECT COUNT(*) FROM information_schema.schemata WHERE schema_name='versions'") == 0 ]]
    "$loader" "$parallel_dir" "${execute[@]}" --threads 2
    restored=$(revision)
    (( restored > before && restored <= during ))
    for table in a b z; do
        total=8192
        if [[ $table == z ]]; then total=1; fi
        valid=$(sql "SELECT COUNT(*), SUM(id BETWEEN 1 AND $total
             AND rev=IF(id=1,$restored,0)
             AND payload=REPEAT(UNHEX(LPAD(HEX(id),4,'0')),1024))
             FROM versions.$table")
        [[ $valid == "$total"$'\t'"$total" ]]
        echo "versions.$table: all $total IDs, revisions and payloads verified at revision $restored"
    done
    [[ $(sql 'SELECT COUNT(*) FROM versions.empty_table') == 0 ]]
    echo "Empty table verified"
done

port=$source_port
client=("${source_client[@]}")
# Reuse the synthetic source. Change both halves of a and two other
# tables atomically. Enlarge a so each streaming query exceeds TCP buffers.
sql "UPDATE versions.a SET payload=REPEAT(payload,4), rev=0;
     UPDATE versions.b SET rev=0;
     UPDATE versions.z SET rev=0;
     CREATE TABLE versions.signed_keys (k BIGINT PRIMARY KEY,v INT) ENGINE=InnoDB;
     INSERT INTO versions.signed_keys VALUES (-9223372036854775808,1),(-1,2),(0,3),(9223372036854775807,4);
     CREATE TABLE versions.sparse (k BIGINT UNSIGNED PRIMARY KEY,v INT) ENGINE=InnoDB;
     INSERT INTO versions.sparse VALUES (0,1),(1,2),(18446744073709551615,3);
     CREATE TABLE versions.unkeyed (k INT,v INT) ENGINE=InnoDB;
     INSERT INTO versions.unkeyed VALUES (1,2),(1,2),(3,4);
     CREATE TABLE versions.pair (k INT,v INT,PRIMARY KEY(k,v)) ENGINE=InnoDB;
     INSERT INTO versions.pair VALUES (1,2),(1,3),(5,6);
     CREATE TABLE versions.words (k VARCHAR(8) PRIMARY KEY,v INT) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
     INSERT INTO versions.words VALUES ('abc',1),('xyz',2);"
edge_rows() {
    for t in signed_keys sparse unkeyed pair words; do
        echo "$t"
        sql "SELECT * FROM versions.$t ORDER BY k,v"
    done
}
edge_rows >"$work/edges"
advance="START TRANSACTION;
    UPDATE versions.a SET rev=rev+1 WHERE id IN (1,4096,4097,8192);
    UPDATE versions.b SET rev=rev+1 WHERE id=1;
    UPDATE versions.z SET rev=rev+1 WHERE id=1;
    COMMIT;"
range_dump() {
    MYDUMPER_USER=reader MYDUMPER_PASSWORD='' target/debug/mydumper-rs "$1" \
        --database versions --port "$port" --rows-per-file 1024 --threads 2 \
        --allow-global-read-lock --split-primary-key
}
observe_ranges() {
    local until_time=$((SECONDS+20))
    local prefix='SELECT `id`,`rev`,`payload` FROM `versions`.`a` WHERE `id` BETWEEN'
    while (( SECONDS < until_time )); do
        scans=$(sql "SELECT PROCESSLIST_ID,PROCESSLIST_INFO FROM performance_schema.threads
            WHERE PROCESSLIST_USER='reader' AND PROCESSLIST_COMMAND='Query'
            AND PROCESSLIST_INFO IN ('$prefix 1 AND 4096 ORDER BY \`id\`',
                                     '$prefix 4097 AND 8192 ORDER BY \`id\`')")
        if [[ $(cut -f1 <<<"$scans" | sort -u | wc -l) == 2 &&
              $(cut -f2 <<<"$scans" | sort -u | wc -l) == 2 ]]; then
            printf 'Concurrent scans of versions.a\n%s\n' "$scans"
            return
        fi
        kill -0 "$export_pid"
    done
    return 1
}
range_dump "$work/range-killed" 2>"$work/range-killed.log" &
export_pid=$!
observe_ranges
sql "KILL CONNECTION ${scans%%$'\t'*}"
if wait "$export_pid"; then echo "Lost range reader accepted"; exit 1; fi
grep 'error:' "$work/range-killed.log"
check_abort "$work/range-killed"

ranges=$work/ranges
range_before=$(revision)
while [[ ! -e $work/range-stop ]]; do sql "$advance"; done &
writer=$!
until (( $(revision) > range_before )); do kill -0 "$writer"; done
range_dump "$ranges" >"$work/range-progress" &
export_pid=$!
observe_ranges
range_during=$(revision)
while (( $(revision) <= range_during )); do kill -0 "$writer"; kill -0 "$export_pid"; done
[[ -f $ranges/dump.partial ]]
echo "Range writer advanced from $range_during to $(revision) before completion"
wait "$export_pid"
touch "$work/range-stop"
wait "$writer"
cat "$work/range-progress"
for n in 00000 00001 00002 00003 100000 100001 100002 100003; do
    [[ -f $ranges/versions.a.$n.native.sql ]]
done
for t in unkeyed pair words; do [[ ! -f $ranges/versions.$t.100000.native.sql ]]; done
[[ ! -f $ranges/versions.empty_table.00000.native.sql ]]
"$loader" "$ranges" --dry-run

start_server
expected_error=dump.partial
expect_failure "$loader" "$work/range-killed" "${execute[@]}"
[[ $(sql "SELECT COUNT(*) FROM information_schema.schemata WHERE schema_name='versions'") == 0 ]]
"$loader" "$ranges" "${execute[@]}" --threads 2
range_rev=$(revision)
(( range_rev > range_before && range_rev <= range_during ))
for table in a b z; do
    total=8192
    copies=1024
    keys=1
    if [[ $table == a ]]; then copies=4096; keys=1,4096,4097,8192; fi
    if [[ $table == z ]]; then total=1; fi
    valid=$(sql "SELECT COUNT(*), SUM(id BETWEEN 1 AND $total
         AND rev=IF(id IN ($keys),$range_rev,0)
         AND payload=REPEAT(UNHEX(LPAD(HEX(id),4,'0')),$copies))
         FROM versions.$table")
    [[ $valid == "$total"$'\t'"$total" ]]
    echo "Range restore versions.$table: $total IDs and payloads verified at revision $range_rev"
done
[[ $(sql 'SELECT COUNT(*) FROM versions.empty_table') == 0 ]]
edge_rows >"$work/restored-edges"
diff -u "$work/edges" "$work/restored-edges"
echo "Empty table, signed and unsigned extremes, sparse keys and three fallback tables verified"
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
for mode in plain gzip zstd; do
    input=$native
    if [[ $mode != plain ]]; then
        start_server
        input=$native-$mode
        suffix=.gz
        if [[ $mode == zstd ]]; then suffix=.zst; fi
        chunk=shop.samples.00001.native.sql$suffix
        [[ -f $input/$chunk && ! -e $input/shop.empty_table.00000.native.sql$suffix ]]
        for fault in checksum truncated corrupt wrong-format; do
            bad=$work/$mode-$fault
            cp -R "$input" "$bad"
            file=$bad/$chunk
            case $fault in
                checksum|truncated) truncate -s -1 "$file" ;;
                corrupt) python3 -c 'import sys
with open(sys.argv[1], "r+b") as f:
    f.seek(-1, 2)
    b = f.read(1)
    f.seek(-1, 2)
    f.write(bytes([b[0] ^ 1]))' "$file" ;;
                wrong-format) printf 'SELECT 1;' > "$file" ;;
            esac
            expected_error='native manifest or SHA-256 mismatch'
            if [[ $fault != checksum ]]; then
                # Recompute the stored-byte hash to exercise the decoder independently.
                digest=$(sha256sum "$file" | cut -d ' ' -f1)
                size=$(stat -c %s "$file")
                sed -i "s/^.* $chunk$/$digest $size $chunk/" "$bad/mydumper-rs.manifest"
                expected_error="$chunk: stream failed"
            fi
            expect_failure "$loader" "$bad" --dry-run
            expect_failure "$loader" "$bad" "${execute[@]}"
            [[ $(sql "SELECT COUNT(*) FROM information_schema.schemata WHERE schema_name='shop'") == 0 ]]
            echo "$mode $fault rejected before CREATE DATABASE"
        done
    fi
    "$loader" "$input" --dry-run
    "$loader" "$input" "${execute[@]}" --threads 2
    snapshot | tee "$work/target"
    diff -u "$work/source" "$work/target"
    echo "Native $mode schema and row comparison passed for all four tables"
done

start_server
"$loader" "$native-split" "${execute[@]}" --threads 2
snapshot >"$work/target"
diff -u "$work/source" "$work/target"
echo "Zstd primary-key split round trip passed"

start_server
echo 'INSERT INTO notes VALUES (1,NULL);' > "$dump/shop.notes.3.sql"
expected_error="shop.notes.3.sql: mysql failed"
expect_failure "$loader" "$dump" "${execute[@]}" --threads 2
[[ $(sql 'SELECT COUNT(*) FROM shop.notes') == 2 ]]

# Exercise batching separately so the default-path assertions above still run.
start_server
sql "CREATE DATABASE bat CHARACTER SET utf8mb4;
     CREATE TABLE bat.a (id BIGINT UNSIGNED PRIMARY KEY, n DECIMAL(12,2), v TEXT) ENGINE=InnoDB;
     INSERT INTO bat.a VALUES (0,NULL,''),(18446744073709551615,-12.30,CONVERT(X'272C3B5C0AE88CB6' USING utf8mb4));
     CREATE TABLE bat.b (v LONGBLOB) ENGINE=InnoDB;
     INSERT INTO bat.b VALUES (X'00FF'),(X'00FF'),(REPEAT(X'00FF',160000)),(NULL);"
batch_snapshot() {
    sql 'SHOW CREATE DATABASE bat; SHOW TABLES FROM bat;
         SHOW CREATE TABLE bat.a; SELECT id,n,HEX(v) FROM bat.a ORDER BY id;
         SHOW CREATE TABLE bat.b; SELECT HEX(v) FROM bat.b ORDER BY LENGTH(v);'
}
batch_snapshot > "$work/before-batch"
MYDUMPER_USER=root MYDUMPER_PASSWORD='' target/debug/mydumper-rs "$work/batch" \
    --database bat --port "$port" --rows-per-file 3
start_server
expected_error="requires a native dump"
expect_failure "$loader" "$dump" "${execute[@]}" --batch-native
"$loader" "$work/batch" "${execute[@]}" --batch-native --threads 2
batch_snapshot > "$work/after-batch"
diff -u "$work/before-batch" "$work/after-batch"
echo "Batched native DDL, duplicate rows, large row and special values verified"

# Reuse the two-container cleanup trap for a fresh pair with opposite offsets.
docker rm -f "$source_server" >/dev/null
source_server=
start_server --default-time-zone=+09:00
source_server=$server
batch_port=$port
server=
start_server --default-time-zone=-07:00
python3 tests/batch_time.py "$batch_port" "$port" "$work/batch-time"
