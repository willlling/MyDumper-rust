#!/usr/bin/env bash
# With VIEW_TEST_BASE, use a local MySQL distribution and private sockets.
# Otherwise start two loopback Docker servers (CI).
set -euo pipefail
case ${1:-} in 8.0|8.4) ;; *) exit 2 ;; esac
umask 077
work=$(mktemp -d "${TMPDIR:-/tmp}/views.XXXXXX")
export HOME="$work" MYSQL_TEST_LOGIN_FILE="$work/.mylogin.cnf"
unset MYSQL_PWD
password=$(openssl rand -hex 24)
servers=()
cleanup() {
    for id in ${servers[@]+"${servers[@]}"}; do
        if [[ -n ${VIEW_TEST_BASE:-} ]]; then
            kill "$id" || true
            wait "$id" || true
        else
            docker rm -f "$id" >/dev/null
        fi
    done
    rm -rf "$work"
}
trap cleanup EXIT
if [[ -n ${VIEW_TEST_BASE:-} ]]; then
    export PATH="$VIEW_TEST_BASE/bin:$PATH"
fi
sql() {
    local side=$1
    shift
    MYSQL_PWD="$password" mysql --no-defaults --default-character-set=utf8mb4 -uroot -BN "${endpoint[side]}" "$@"
}
for side in 0 1; do
    if [[ -n ${VIEW_TEST_BASE:-} ]]; then
        endpoint[side]="--socket=$work/$side.sock"
        args=(--no-defaults --basedir="$VIEW_TEST_BASE" --datadir="$work/d$side" --lower-case-table-names=0
              --skip-networking --mysqlx=off "${endpoint[side]}" --log-error="$work/$side.log")
        mysqld "${args[@]}" --initialize-insecure || { cat "$work/$side.log"; exit 1; }
        mysqld "${args[@]}" &
        servers+=("$!")
        for _ in {1..60}; do
            if mysql --no-defaults -uroot "${endpoint[side]}" -e "ALTER USER CURRENT_USER() IDENTIFIED BY '$password'" 2>/dev/null; then break; fi
            sleep 1
        done
    else
        id=$(docker run --rm -d -p 127.0.0.1::3306 -e MYSQL_ROOT_HOST=% -e MYSQL_ROOT_PASSWORD="$password" "mysql:$1")
        servers+=("$id")
        port=$(docker port "$id" 3306/tcp | sed -n 's/^127\.0\.0\.1://p')
        [[ $port =~ ^[0-9]+$ ]]
        endpoint[side]="--port=$port"
        # Force loopback TCP for the test client too.
        export MYSQL_HOST=127.0.0.1
    fi
    for _ in {1..90}; do
        if sql "$side" -e 'SELECT VERSION()' 2>/dev/null | grep -F "$1."; then break; fi
        sleep 1
    done
    sql "$side" -e "CREATE USER 'owner'@'%' IDENTIFIED BY '$password'; GRANT ALL ON *.* TO 'owner'@'%';
        CREATE USER 'caller'@'%' IDENTIFIED BY '$password'; CREATE USER 'limited'@'%' IDENTIFIED BY '$password'; GRANT SELECT,REFERENCES,TRIGGER,EVENT ON *.* TO 'limited'@'%';"
    conn[side]=${endpoint[side]/=/ }
done
for user in owner limited root; do
    printf '[client]\nuser=%s\npassword=%s\n' "$user" "$password" >"$work/$user"
done
owner() { sql 0 -uowner -e "$1"; }
owner 'CREATE DATABASE shop; USE shop;
 CREATE TABLE parent (id INT PRIMARY KEY);
 CREATE TABLE child (id INT PRIMARY KEY,p INT,CONSTRAINT fk FOREIGN KEY(p) REFERENCES parent(id));
 CREATE TABLE empty_t (id INT PRIMARY KEY);
 INSERT INTO parent VALUES (3),(4);
 INSERT INTO child VALUES (1,3),(2,4);
 CREATE SQL SECURITY INVOKER VIEW `z 反``引` (`key id`,`引用`) AS SELECT id,p FROM child;
 CREATE SQL SECURITY INVOKER VIEW mid AS SELECT `引用` AS `ref`,`key id` AS k FROM `z 反``引`;
 CREATE SQL SECURITY INVOKER VIEW a AS SELECT k,ref FROM mid;
 CREATE SQL SECURITY INVOKER VIEW blank AS SELECT id FROM empty_t;'
dump() { target/debug/mydumper-rs "$1" --database shop --defaults-file "$work/${user:-owner}" ${conn[0]} --rows-per-file 1 "${@:2}"; }
load() { target/debug/myloader-rs "$1" --execute --defaults-file "$work/${user:-owner}" ${conn[1]} "${@:2}"; }
reject() {
    if "$@" >"$work/out" 2>"$work/err"; then echo "unexpected success: $1"; exit 1; fi
    cat "$work/err"
}
user=owner
reject dump "$work/default"
user=limited reject dump "$work/limited-dump" --views
dump "$work/good" --compress gzip --views
dir="$work/good"
target/debug/myloader-rs "$dir" --dry-run --views
if [[ -n ${OLD_LOADER:-} ]]; then
    reject "$OLD_LOADER" "$dir" --dry-run
    reject "$OLD_LOADER" "$dir" --dry-run --foreign-keys
fi
reject load "$dir"
reject load "$dir" --foreign-keys
reject load "$dir" --batch-native --views
reject load "$dir" --resume "$work/receipt" --views
reject load "$dir" --resumable "$work/receipt" --views
reject load "$dir" -B other --views
user=root reject load "$dir" --views
user=limited reject load "$dir" --views
cp -R "$dir" "$work/bad"
printf ' ' >>"$work/bad/views.json"
reject load "$work/bad" --views
grep -F 'SHA-256 mismatch' "$work/err"
rm "$work/bad/views.json"
reject load "$work/bad" --views
[[ $(sql 1 -e "SELECT COUNT(*) FROM information_schema.schemata WHERE schema_name NOT IN ('mysql','sys','information_schema','performance_schema')") = 0 ]]
sql 1 -e 'SHOW GRANTS FOR owner@"%"' >"$work/grants"
load "$dir" --views --threads 3
sql 1 -e 'SHOW GRANTS FOR owner@"%"' | diff -u "$work/grants" -
inspect() {
    sql "$1" -e 'SHOW CREATE VIEW shop.`z 反``引`; SHOW CREATE VIEW shop.mid; SHOW CREATE VIEW shop.a; SHOW CREATE VIEW shop.blank;
    SELECT * FROM shop.`z 反``引` ORDER BY 1; SELECT * FROM shop.mid ORDER BY 1; SELECT * FROM shop.a ORDER BY 1; SELECT COUNT(*) FROM shop.blank;
    SELECT table_name,ordinal_position,column_name,column_type FROM information_schema.columns WHERE table_schema="shop" ORDER BY 1,2;
    SELECT table_name,definer,security_type,check_option,is_updatable FROM information_schema.views WHERE table_schema="shop" ORDER BY 1;
    SELECT constraint_name FROM information_schema.referential_constraints WHERE constraint_schema="shop";'
}
inspect 0 >"$work/source"
inspect 1 | tee "$work/target" | diff -u "$work/source" -
cat "$work/target"
# An invoker with just the outer view grant cannot read underlying data.
for side in 0 1; do
    sql "$side" -e "GRANT SELECT ON shop.a TO caller@'%'"
    reject sql "$side" -ucaller -e 'SELECT * FROM shop.a'
    grep -q 1356 "$work/err"
    sql "$side" -e "GRANT SELECT ON shop.* TO caller@'%'"
    sql "$side" -ucaller -e 'SELECT * FROM shop.a ORDER BY k' >"$work/caller$side"
done
diff -u "$work/caller0" "$work/caller1"
owner 'ALTER TABLE shop.child DROP FOREIGN KEY fk'
dump "$work/nofk" --views
sql 1 -e 'DROP DATABASE shop'
load "$work/nofk" --views
inspect 0 >"$work/source"
inspect 1 | diff -u "$work/source" -
owner 'CREATE DATABASE other; CREATE TABLE other.t(id INT); CREATE SQL SECURITY INVOKER VIEW shop.bad AS SELECT id FROM other.t'
reject dump "$work/cross" --views
owner 'DROP VIEW shop.bad; CREATE SQL SECURITY INVOKER VIEW other.v AS SELECT id FROM shop.parent'
reject dump "$work/inbound" --views
owner 'DROP VIEW other.v; CREATE VIEW shop.bad AS SELECT id FROM shop.parent'
reject dump "$work/security" --views
owner 'DROP VIEW shop.bad; CREATE SQL SECURITY INVOKER VIEW shop.bad AS SELECT RAND() AS r FROM shop.parent'
reject dump "$work/dynamic" --views
owner 'DROP VIEW shop.bad'
sql 0 -e 'CREATE SQL SECURITY INVOKER VIEW shop.bad AS SELECT id FROM shop.parent'
reject dump "$work/definer" --views
owner 'DROP VIEW shop.bad; DROP TABLE shop.empty_t'
reject dump "$work/missing" --views
