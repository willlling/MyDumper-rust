#!/usr/bin/env bash
# Use only servers bootstrapped here. No TCP, external credentials or grants.
set -euo pipefail
case ${1:-} in 8.0|8.4) ;; *) exit 2 ;; esac
v=$1
work=$(mktemp -d /tmp/programs.XXXXXX)
server=
pid=
stop_server() {
    if [[ -n $server ]]; then docker rm -f "$server" >/dev/null; fi
    if [[ -n $pid ]]; then kill "$pid" || true; wait "$pid" || true; fi
    pid=
    server=
}
cleanup() {
    stop_server
    rm -rf "$work"
}
trap cleanup EXIT
export HOME="$work" MYSQL_TEST_LOGIN_FILE="$work/no-login"
unset MYSQL_PWD
export MYDUMPER_USER=root MYDUMPER_PASSWORD='' MYLOADER_USER=root MYLOADER_PASSWORD=''
sql() { mysql --no-defaults --protocol=SOCKET --socket="$sock" -uroot -BN --default-character-set=utf8mb4 "$@"; }
start_server() {
    sock="$work/$1.sock"
    args=(--no-defaults --datadir="$work/$1" --secure-file-priv=NULL --socket="$sock" --pid-file="$work/$1.pid"
          --skip-networking --mysqlx=0 --skip-log-bin --event-scheduler=DISABLED
          --automatic-sp-privileges=OFF --lower-case-table-names=1)
    if [[ -n ${MYSQL_BASE:-} ]]; then
        export PATH="$MYSQL_BASE/bin:$PATH"
        args+=(--basedir="$MYSQL_BASE")
        mysqld "${args[@]}" --initialize-insecure
        mysqld "${args[@]}" &
        pid=$!
    else
        # Bypass image initialization scripts. Only the socket owner can connect.
        run=(docker run --rm --network none --user "$(id -u):$(id -g)" -v "$work:$work" --entrypoint mysqld)
        "${run[@]}" "mysql:$v" "${args[@]}" --initialize-insecure
        server=$("${run[@]}" -d "mysql:$v" "${args[@]}")
    fi
    for _ in {1..90}; do
        if sql -e 'SELECT VERSION()' 2>/dev/null | grep -F "$v."; then break; fi
        sleep 1
    done
    [[ $(sql -e 'SELECT VERSION()') == "$v".* ]]
}
start_server source
reject() {
    if "$@" >"$work/out" 2>"$work/error"; then echo "unexpected success: $*" >&2; exit 1; fi
    cat "$work/error"
}
programs() { target/debug/mydumper-programs "$1" "$work/$2" --database demo --socket "$sock"; }
empty() { [[ $(sql -e "SELECT COUNT(*) FROM information_schema.schemata WHERE schema_name='demo'") == 0 ]]; }
catalog() {
    sql demo <<'SQL'
SHOW CREATE FUNCTION fn_scale;
SHOW CREATE PROCEDURE sp_find;
SHOW CREATE EVENT ev_daily;
SELECT routine_name,security_type,is_deterministic,sql_data_access,sql_mode,definer FROM information_schema.routines WHERE routine_schema='demo' ORDER BY 1;
SELECT specific_name,ordinal_position,parameter_mode,parameter_name,dtd_identifier FROM information_schema.parameters WHERE specific_schema='demo' ORDER BY 1,2;
SELECT status,time_zone,starts,ends,interval_field,interval_value,last_executed,on_completion FROM information_schema.events WHERE event_schema='demo';
SELECT id FROM items ORDER BY id;
SHOW GRANTS;
SELECT * FROM mysql.procs_priv;
SQL
}
sql <<'SQL'
CREATE DATABASE demo CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci;
USE demo;
CREATE TABLE items(id INT PRIMARY KEY) ENGINE=InnoDB;
INSERT INTO items VALUES(-1),(7),(42);
SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci;
SET time_zone='+00:00';
CREATE FUNCTION fn_scale(p INT) RETURNS INT DETERMINISTIC NO SQL SQL SECURITY INVOKER RETURN p * 3;
SET sql_mode='STRICT_TRANS_TABLES';
CREATE PROCEDURE sp_find(IN p INT) READS SQL DATA SQL SECURITY INVOKER SELECT demo.fn_scale(p) FROM `items` WHERE id = p;
SET sql_mode='STRICT_ALL_TABLES';
CREATE EVENT ev_daily ON SCHEDULE EVERY 1 DAY STARTS '2025-01-01 00:00:00' ON COMPLETION PRESERVE DISABLE DO DO demo.fn_scale(1);
CREATE USER 'blind'@'localhost';
SQL
catalog >"$work/before"
programs dump ok
reject target/debug/mydumper-rs "$work/default" --database demo --socket "$sock" --rows-per-file 10
reject target/debug/myloader-rs "$work/ok" --dry-run
MYDUMPER_USER=blind reject programs dump blind
grep -F 'missing direct global' "$work/error"
for body in 'SELECT other.fn_scale(p)' 'PREPARE stmt FROM @stmt' 'SELECT demo.absent(p)'; do
    sql demo -e "CREATE PROCEDURE sp_bad(IN p INT) READS SQL DATA SQL SECURITY INVOKER $body"
    reject programs dump bad
    [[ ! -e $work/bad ]]
    sql demo -e 'DROP PROCEDURE sp_bad'
done
sql demo -e 'CREATE FUNCTION fn_def(p INT) RETURNS INT DETERMINISTIC NO SQL RETURN p + 1'
reject programs dump def
sql demo -e "DROP FUNCTION fn_def; SET time_zone='+01:00'; CREATE EVENT ev_zone ON SCHEDULE EVERY 1 DAY STARTS '2025-01-01 00:00:00' ON COMPLETION PRESERVE DISABLE DO DO demo.fn_scale(1)"
reject programs dump zone
sql demo -e 'DROP EVENT ev_zone; DROP TABLE items'
reject programs dump missing
stop_server
start_server target
sql -e "CREATE USER 'blind'@'localhost'"
empty
MYLOADER_USER=blind reject programs restore ok
grep -F 'missing direct global' "$work/error"
empty
reject target/debug/myloader-rs "$work/ok" --execute --socket "$sock" --batch-native
empty
python3 - "$work" <<'PY'
import pathlib, hashlib, sys
base = pathlib.Path(sys.argv[1])
source = base / 'ok/programs-v1.sha256'
header, data = source.read_bytes().split(b'\n', 1)
for i, (old, new) in enumerate([
        (b'p * 3', b'p * 4'), (b'DISABLE DO', b'ENABLE DO'),
        (b'INVOKER', b'DEFINER'), (b'p * 3', b'p * 3; DROP DATABASE demo'),
        (b'demo.fn_scale', b'other.fn_scale'), (b'WHERE id = p', b'WHERE id = p /* */'),
        (b'root', b'other'), (b'2025-01-01', b'2025-02-29'),
        (b'STRICT_ALL_TABLES', b'ANSI_QUOTES'), (b'items', b'absent')]):
    path = base / str(i)
    path.mkdir()
    changed = data.replace(old, new, 1)
    assert changed != data
    if i:
        header = b'mydumper-rs programs-v1 ' + hashlib.sha256(changed).hexdigest().encode()
    (path / source.name).write_bytes(header + b'\n' + changed)
PY
for i in {0..9}; do
    reject programs restore "$i"
    if [[ $i == 0 ]]; then grep -F SHA-256 "$work/error"; fi
    empty
done
mkdir "$work/mixed"
cp "$work/ok/programs-v1.sha256" "$work/mixed/"
touch "$work/mixed/demo-schema-create.native.sql"
reject programs restore mixed
empty
programs restore ok
reject programs dump ok
programs dump again
cmp "$work/ok/programs-v1.sha256" "$work/again/programs-v1.sha256"
catalog >"$work/after"
diff -u "$work/before" "$work/after"
reject programs restore ok
[[ $(sql -e "SELECT @@event_scheduler,status,last_executed FROM information_schema.events WHERE event_schema='demo'") == $'DISABLED\tDISABLED\tNULL' ]]
# Reduce the disposable bootstrap account before opening fresh caller sessions.
# Keep SELECT and EXECUTE only. No routine has been invoked during backup/restore.
sql -e 'SHOW GRANTS' | while IFS= read -r line; do
    if [[ $line == 'GRANT '*" ON *.* TO "* ]]; then
        privs=${line#GRANT }
        privs=${privs%% ON *.* TO *}
        privs=${privs/SELECT, /}
        privs=${privs/EXECUTE, /}
        sql -e "REVOKE $privs ON *.* FROM 'root'@'localhost'"
    fi
done
sql -e "REVOKE PROXY ON ''@'' FROM 'root'@'localhost'"
sql -e "REVOKE GRANT OPTION ON *.* FROM 'root'@'localhost'"
[[ $(sql -e 'SHOW GRANTS') == 'GRANT SELECT, EXECUTE ON *.* TO `root`@`localhost`' ]]
reject sql demo -e 'INSERT INTO items VALUES(99)'
[[ $(sql demo -e 'SELECT demo.fn_scale(-2),demo.fn_scale(NULL); CALL sp_find(7); CALL sp_find(8)') == $'-6\tNULL\n21' ]]
reject sql demo -e 'SELECT demo.fn_scale(2147483647)'
grep -E '1264|1690' "$work/error"
reject programs dump limited
grep -F 'missing direct global EVENT' "$work/error"
echo "programs-v1 MySQL $v passed"
