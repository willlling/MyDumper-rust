#!/usr/bin/env bash
set -euo pipefail

work=$(mktemp -d "$PWD/target/delta.XXXXXX")
containers=""
pids=""
cleanup() {
    for id in $containers; do docker rm -f "$id" >/dev/null || true; done
    for pid in $pids; do kill "$pid" || true; wait "$pid" || true; done
    rm -rf "$work"
}
trap cleanup EXIT
export HOME="$work" MYSQL_TEST_LOGIN_FILE="$work/.mylogin.cnf"
unset MYSQL_PWD
mysql_config_editor set --login-path=delta --user=root
sql() {
    mysql --no-defaults --login-path=delta --protocol=TCP -h127.0.0.1 -P"$1" \
        --default-character-set=utf8mb4 -BN -e "$2"
}

# Disposable loopback-only servers on a trusted single-user test host.
start() {
    local id expected data
    if [[ $(uname) == Darwin ]]; then
        data="$work/$1"
        port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
        opts=(--no-defaults --basedir="$(dirname "$(dirname "$(command -v mysqld)")")" --datadir="$data" --secure-file-priv=NULL)
        mysqld "${opts[@]}" --initialize-insecure
        mysqld "${opts[@]}" --bind-address=127.0.0.1 --port="$port" --mysqlx=OFF \
            --socket="$1.sock" --pid-file="$data/server.pid" --skip-log-bin &
        pids="$pids $!"
        expected="$data/"
        query='SELECT @@datadir'
    else
        id=$(docker run -d --rm -e MYSQL_ALLOW_EMPTY_PASSWORD=yes -e MYSQL_ROOT_HOST=% \
            -p 127.0.0.1::3306 mysql:8.0)
        containers="$containers $id"
        port=$(docker port "$id" 3306/tcp | sed -n 's/^127\.0\.0\.1://p')
        [[ $port =~ ^[0-9]+$ ]]
        expected=$(docker inspect -f '{{.Config.Hostname}}' "$id")
        query='SELECT @@hostname'
    fi
    for _ in {1..90}; do
        if [[ $(sql "$port" "$query" 2>/dev/null) == "$expected" ]]; then
            printf '%s MySQL ' "$1"
            sql "$port" 'SELECT VERSION()' | grep '^8\.0\.'
            return
        fi
        sleep 1
    done
    exit 1
}
start source
src=$port
start destination
dst=$port
[[ $src != "$dst" ]]
dump() {
    MYDUMPER_USER=root MYDUMPER_PASSWORD='' target/debug/mydumper-rs "$work/$1" \
        --database shop --port "$src" --rows-per-file 2
}
sql "$src" "CREATE DATABASE shop CHARACTER SET utf8mb4;
    USE shop;
    CREATE TABLE records(id INT PRIMARY KEY, label TEXT, payload BLOB, price DECIMAL(9,2));
    INSERT INTO records VALUES (1,'old',NULL,1),(3,NULL,X'',NULL),(4,'delete',NULL,0),(7,'tail',NULL,0),(9,'last',NULL,0);
    CREATE TABLE bag(v TEXT);
    INSERT INTO bag VALUES ('重复'),('重复'),(NULL);
    CREATE TABLE blank(id INT PRIMARY KEY);
    CREATE TABLE obsolete(i INT);"
dump A
echo 'B updates key 1, deletes 4/7/9, fills 2, appends 10, alters bag and replaces obsolete with added'
sql "$src" "USE shop;
    UPDATE records SET label='茶🌱',payload=X'00FF0A',price=-1.25 WHERE id=1;
    DELETE FROM records WHERE id IN (4,7,9);
    INSERT INTO records VALUES (2,'hole',X'FF',0),(10,'new',NULL,3);
    ALTER TABLE bag ADD COLUMN n INT DEFAULT 8;
    INSERT INTO bag VALUES ('more',NULL);
    DROP TABLE obsolete;
    CREATE TABLE added(k INT PRIMARY KEY);
    INSERT INTO added VALUES (5);"
dump B
delta=target/debug/mydumper-delta
echo 'Pack A to B'
"$delta" pack "$work/A" "$work/B" "$work/D"
echo 'Materialize B from A and the delta'
"$delta" materialize "$work/A" "$work/D" "$work/restored"
diff -r "$work/B" "$work/restored"
echo 'All reconstructed files match B byte for byte'
wc -c "$work/D/"*
target/debug/myloader-rs "$work/restored" --execute --port "$dst" --login-path delta
compare() {
    sql "$1" "SHOW CREATE DATABASE shop; USE shop; SHOW TABLES;
        SHOW CREATE TABLE records; SELECT id,HEX(label),HEX(payload),price FROM records ORDER BY id;
        SHOW CREATE TABLE bag; SELECT HEX(v),n FROM bag ORDER BY HEX(v),n;
        SHOW CREATE TABLE blank; SELECT * FROM blank;
        SHOW CREATE TABLE added; SELECT k FROM added ORDER BY k;"
}
compare "$src" > "$work/expected"
compare "$dst" > "$work/actual"
diff -u "$work/expected" "$work/actual"
echo 'Database and table DDL, table list and all rows match, including duplicate rows without a key'
cat "$work/actual"
reject() {
    if "$delta" materialize "$work/$1" "$work/D" "$work/$2"; then exit 1; fi
    [[ ! -e "$work/$2/mydumper-rs.manifest" ]]
    if target/debug/myloader-rs "$work/$2" --dry-run; then exit 1; fi
    echo "Rejected $2 without a loadable snapshot"
}
reject B wrong-base
printf x >> "$work/D/shop.records.00000.native.sql"
reject A corrupt-delta

source tests/remap.sh
