#!/usr/bin/env bash
set -euo pipefail
case ${1:-} in 8.0|8.4) ;; *) exit 2 ;; esac
work=$(mktemp -d)
server=
cleanup() {
    if [[ -n $server ]]; then docker rm -f "$server" >/dev/null; fi
    rm -rf "$work"
}
trap cleanup EXIT
export HOME="$work" MYSQL_TEST_LOGIN_FILE="$work/.mylogin.cnf"
unset MYSQL_PWD
export MYDUMPER_USER=root MYDUMPER_PASSWORD
MYDUMPER_PASSWORD=$(openssl rand -hex 24)
server=$(docker run --rm -d -p 127.0.0.1::3306 -e MYSQL_ROOT_HOST=% \
    -e MYSQL_ROOT_PASSWORD="$MYDUMPER_PASSWORD" "mysql:$1")
port=$(docker port "$server" 3306/tcp | sed -n 's/^127\.0\.0\.1://p')
[[ $port =~ ^[0-9]+$ ]]
sql() { MYSQL_PWD="$MYDUMPER_PASSWORD" mysql --no-defaults --protocol=TCP -h127.0.0.1 -P"$port" -uroot -BN "$@"; }
for _ in {1..90}; do
    if sql -e 'SELECT VERSION()' 2>/dev/null | grep -F "$1."; then break; fi
    sleep 1
done
# Ephemeral login path in a private HOME, on a disposable loopback instance.
account="fk_$(openssl rand -hex 12)"
mysql_config_editor set --login-path=ci --user="$account"
sql <<SQL
CREATE USER '$account'@'%';
GRANT ALL ON *.* TO '$account'@'%';
CREATE USER 'reader'@'%' IDENTIFIED BY '$MYDUMPER_PASSWORD';
GRANT SELECT, TRIGGER, EVENT ON *.* TO 'reader'@'%';
CREATE DATABASE shop;
USE shop;
CREATE TABLE z (b INT, a INT, PRIMARY KEY(b,a)) ENGINE=InnoDB;
CREATE TABLE a (id INT PRIMARY KEY, x INT, y INT, p INT, c INT,
  note VARCHAR(120) DEFAULT 'CONSTRAINT fake FOREIGN KEY (x), REFERENCES z',
  CONSTRAINT pair_fk FOREIGN KEY(x,y) REFERENCES z(b,a) ON UPDATE CASCADE ON DELETE RESTRICT,
  CONSTRAINT self_fk FOREIGN KEY(p) REFERENCES a(id) ON DELETE SET NULL) ENGINE=InnoDB;
CREATE TABLE cycle (id INT PRIMARY KEY, aid INT,
  CONSTRAINT back_fk FOREIGN KEY(aid) REFERENCES a(id)) ENGINE=InnoDB;
ALTER TABLE a ADD CONSTRAINT cycle_fk FOREIGN KEY(c) REFERENCES cycle(id);
INSERT INTO z VALUES(1,2);
INSERT INTO a(id,x,y,p) VALUES(1,1,2,NULL),(2,NULL,NULL,1);
INSERT INTO cycle VALUES(4,1);
UPDATE a SET c=4 WHERE id=1;
SQL
dump() { target/debug/mydumper-rs "$1" --database shop --port "$port" --rows-per-file 1 "${@:2}"; }
loader=target/debug/myloader-rs
execute=(--execute --port "$port" --login-path ci)
restore() { "$loader" "$1" "${execute[@]}" --foreign-keys --threads 4; }
reject() {
    if "$@" >"$work/out" 2>"$work/error"; then echo "unexpected success: $*" >&2; exit 1; fi
    ! grep -q 'foreign keys verified' "$work/out" || exit 1
    cat "$work/error"
}
reject dump "$work/default"
MYDUMPER_USER=reader reject dump "$work/read" --foreign-keys
grep -F REFERENCES "$work/error"
sql -e 'CREATE DATABASE outside_db; CREATE TABLE outside_db.dep (a INT, FOREIGN KEY(a) REFERENCES shop.a(id))'
reject dump "$work/inbound" --foreign-keys
sql -e 'DROP DATABASE outside_db'
dump "$work/plain" --foreign-keys
dump "$work/gzip" --compress gzip --foreign-keys
dump "$work/zstd" --compress zstd --foreign-keys
# Produce a genuinely sealed snapshot of inconsistent source rows.
sql -e 'SET SESSION foreign_key_checks=0; INSERT INTO shop.a(id,x,y) VALUES(3,9,9)'
dump "$work/orphan" --foreign-keys
sql -e 'DROP DATABASE shop'
for codec in plain gzip zstd; do
    dir=$work/$codec
    reject "$loader" "$dir" --dry-run
    reject "$loader" "$dir" "${execute[@]}" --batch-native --foreign-keys
    "$loader" "$dir" --dry-run --foreign-keys
    for fault in missing truncated digest; do
        bad=$work/$codec-$fault
        cp -R "$dir" "$bad"
        schema=("$bad"/shop.a-schema.fk.native.sql*)
        case $fault in
            missing) rm "${schema[0]}" ;;
            truncated) truncate -s 15 "${schema[0]}" ;;
            digest) sed -i '/shop.a-schema/s/^./x/' "$bad/mydumper-rs.manifest" ;;
        esac
        reject restore "$bad"
        [[ -z $(sql -e "SHOW DATABASES LIKE 'shop'") ]]
    done
    restore "$dir" | grep 'foreign keys verified'
    [[ $(sql -e 'SELECT COUNT(*) FROM shop.a JOIN shop.z ON x=b AND y=a JOIN shop.cycle ON c=cycle.id AND aid=shop.a.id') == 1 ]]
    [[ $(sql -e 'SELECT p FROM shop.a WHERE id=2') == 1 ]]
    sql -e 'UPDATE shop.z SET b=7'
    [[ $(sql -e 'SELECT x FROM shop.a WHERE id=1') == 7 ]]
    reject sql -e 'DELETE FROM shop.z'
    reject sql -e 'INSERT INTO shop.a(id,x,y) VALUES(3,9,9)'
    sql -e 'DROP DATABASE shop'
    echo "$codec round trip verified"
done
reject restore "$work/orphan"
grep -F 'ALTER failed' "$work/error"
[[ $(sql -e 'SELECT COUNT(*) FROM shop.a') == 3 ]]
echo 'InnoDB rejected the orphan after data load'
