# Sourced only with the two disposable servers and private login from mysql8.sh.
charset_sql() {
    mysql --no-defaults --login-path=ci --protocol=TCP -h127.0.0.1 -P"$1" \
        --default-character-set=utf8mb4 -BN -e "$2"
}

charset_snapshot() {
    charset_sql "$1" "SET time_zone='+00:00'; USE mixed;
        SHOW CREATE DATABASE mixed;
        SHOW CREATE TABLE words; SHOW CREATE TABLE bag; SHOW CREATE TABLE blank;
        SELECT table_name,column_name,character_set_name,collation_name,HEX(column_comment)
          FROM information_schema.columns WHERE table_schema='mixed'
          ORDER BY table_name,ordinal_position;
        START TRANSACTION;
        INSERT INTO words(id) VALUES(99);
        SELECT id,HEX(l),CHAR_LENGTH(l),HEX(g),CHAR_LENGTH(g),HEX(u),CHAR_LENGTH(u),
               HEX(m),CHAR_LENGTH(m),HEX(b),stamp FROM words ORDER BY id;
        SELECT id FROM words ORDER BY l,id;
        SELECT id FROM words ORDER BY g,id;
        SELECT id FROM words ORDER BY u,id;
        SELECT HEX(v),CHAR_LENGTH(v) FROM bag ORDER BY HEX(v);
        SELECT COUNT(*) FROM blank;
        ROLLBACK"
    if charset_sql "$1" "INSERT INTO mixed.words(id,l) VALUES(100,'ALPHA')" 2>"$work/error"; then
        return 1
    fi
    grep -q 'ERROR 1062' "$work/error"
}

charset_test() (
    local src=$1 dst=$2 dir=$work/charset fault mode ddl p cs
    export MYDUMPER_USER=root MYDUMPER_PASSWORD='' MYLOADER_USER=root MYLOADER_PASSWORD=''
    for p in "$src" "$dst"; do
        charset_sql "$p" 'SELECT VERSION(),@@character_set_server,@@time_zone'
    done
    charset_sql "$src" "$(cat <<'SQL'
CREATE DATABASE mixed CHARACTER SET latin1 COLLATE latin1_general_ci;
USE mixed;
CREATE TABLE words(
  id INT PRIMARY KEY,
  l VARCHAR(32) CHARACTER SET latin1 COLLATE latin1_general_ci DEFAULT 'é''\\n' UNIQUE,
  g VARCHAR(32) CHARACTER SET gbk COLLATE gbk_bin DEFAULT '乗''\\z' COMMENT '中文''\\n',
  u CHAR(12) CHARACTER SET utf8mb3 COLLATE utf8mb3_bin DEFAULT '茶''\\t',
  m TEXT CHARACTER SET utf8mb4, b BLOB, stamp TIMESTAMP NULL
) ENGINE=InnoDB CHARACTER SET gbk COLLATE gbk_bin COMMENT='表''\\path';
INSERT INTO words VALUES
 (1,'alpha',X'815C275C00','茶','🌱',X'FF00815C','2024-01-01 10:00:00'),
 (2,X'80E9','中文','汉字','',X'',NULL),
 (3,NULL,NULL,NULL,NULL,NULL,NULL),
 (4,'z','','',NULL,X'80',NULL);
CREATE TABLE bag(v TEXT CHARACTER SET utf8mb3 COLLATE utf8mb3_unicode_ci) CHARACTER SET utf8mb3 COLLATE utf8mb3_unicode_ci;
INSERT INTO bag VALUES('茶'),('茶'),(NULL),('');
CREATE TABLE blank(v VARCHAR(32) CHARACTER SET gbk DEFAULT '乗') CHARACTER SET latin1;
SQL
)"
    charset_snapshot "$src" > "$work/expected-charset"
    target/debug/mydumper-rs "$dir" --database mixed --port "$src" --rows-per-file 2 \
        --threads 2 --allow-global-read-lock --split-primary-key
    grep -F "X'815c275c00'" "$dir/mixed.words.00000.native.sql"
    [[ -f "$dir/mixed.words.100000.native.sql" ]]
    for mode in plain batch resumable; do
        case $mode in
            plain) "$loader" "$dir" --execute --port "$dst" --login-path ci ;;
            batch) "$loader" "$dir" --execute --port "$dst" --login-path ci --batch-native --threads 2 ;;
            resumable)
                "$loader" "$dir" --execute --port "$dst" --resumable "$work/receipt"
                "$loader" "$dir" --execute --port "$dst" --resume "$work/receipt" ;;
        esac
        charset_snapshot "$dst" > "$work/actual-charset"
        diff -u "$work/expected-charset" "$work/actual-charset"
        if [[ $mode == resumable ]]; then
            charset_sql "$dst" "UPDATE mixed.words SET l='ALPHA' WHERE id=1"
            if "$loader" "$dir" --execute --port "$dst" --resume "$work/receipt" 2>"$work/error"; then
                return 1
            fi
            grep -F 'target row content mismatch: words' "$work/error"
            charset_sql "$dst" 'DROP DATABASE _myloader_rs_v1'
        fi
        charset_sql "$dst" 'DROP DATABASE mixed'
    done
    for fault in default value charset table; do
        case $fault in
            default) ddl="(v VARCHAR(4) DEFAULT X'A140') CHARSET=gbk" ;;
            value) ddl="(v TEXT) CHARSET=gbk; INSERT INTO bad VALUES(X'A140')" ;;
            charset) ddl="(v TEXT CHARACTER SET sjis) CHARSET=latin1" ;;
            table) ddl="(v INT) CHARSET=sjis" ;;
        esac
        charset_sql "$src" "USE mixed; CREATE TABLE bad $ddl"
        dir=$work/charset-$fault
        if target/debug/mydumper-rs "$dir" --database mixed --port "$src" --rows-per-file 2 2>"$work/error"; then
            return 1
        fi
        grep -E 'lossy text|unsupported text character set' "$work/error"
        [[ -f $dir/dump.partial && ! -f $dir/mydumper-rs.manifest ]]
        charset_sql "$src" 'DROP TABLE mixed.bad'
    done
    charset_sql "$src" 'DROP DATABASE mixed'
    for cs in gbk utf8mb3; do
        dir=$work/inherit-$cs
        charset_sql "$src" "CREATE DATABASE mixed CHARACTER SET $cs;
            CREATE TABLE mixed.inherited(v VARCHAR(10)); INSERT INTO mixed.inherited VALUES('茶')"
        if charset_sql "$src" "SET sql_mode='STRICT_ALL_TABLES';
            INSERT INTO mixed.inherited VALUES(X'81')" 2>"$work/error"; then
            return 1
        fi
        grep -q 'ERROR 1366' "$work/error"
        target/debug/mydumper-rs "$dir" --database mixed --port "$src" --rows-per-file 1
        "$loader" "$dir" --execute --port "$dst" --login-path ci
        for p in "$src" "$dst"; do
            charset_sql "$p" "SHOW CREATE DATABASE mixed; SHOW CREATE TABLE mixed.inherited;
                SELECT HEX(v),CHAR_LENGTH(v),CHARSET(v),COLLATION(v) FROM mixed.inherited" > "$work/$p"
            charset_sql "$p" 'DROP DATABASE mixed'
        done
        diff -u "$work/$src" "$work/$dst"
    done
)
