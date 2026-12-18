# Sourced by mysql8.sh with two disposable servers and its private login path.
temporal_sql() {
    mysql --no-defaults --login-path=ci --protocol=TCP -h127.0.0.1 -P"$1" -BN -e "$2"
}

temporal_snapshot() {
    local p
    for p in {0..6}; do
        temporal_sql "$1" "SET SESSION time_zone='+00:00';
            SHOW CREATE TABLE moments.t$p;
            SELECT *, UNIX_TIMESTAMP(created_at), UNIX_TIMESTAMP(updated_at),
                MICROSECOND(wall), MICROSECOND(created_at), TIME_TO_SEC(span)
                FROM moments.t$p ORDER BY id"
    done
}

temporal_defaults() {
    temporal_sql "$1" "SET SESSION time_zone='+00:00';
        START TRANSACTION;
        SET timestamp=1700000000;
        INSERT INTO moments.t6(id) VALUES (99);
        SELECT UNIX_TIMESTAMP(created_at), UNIX_TIMESTAMP(updated_at) FROM moments.t6 WHERE id=99;
        SET timestamp=1700000001;
        UPDATE moments.t6 SET d='2024-03-01' WHERE id=99;
        SELECT UNIX_TIMESTAMP(created_at), UNIX_TIMESTAMP(updated_at) FROM moments.t6 WHERE id=99;
        ROLLBACK"
}

temporal_dump() {
    local dir=$1 port=$2
    shift 2
    MYDUMPER_USER=root MYDUMPER_PASSWORD='' target/debug/mydumper-rs "$dir" \
        --database moments --port "$port" --rows-per-file 1 "$@"
}

temporal_test() {
    local source_port=$1 target_port=$2 p fsp mode dir file fault ddl
    local fraction=123456 threads
    for p in "$source_port" "$target_port"; do
        temporal_sql "$p" 'SELECT VERSION(), @@global.time_zone, @@session.time_zone'
    done
    [[ $(temporal_sql "$source_port" 'SELECT @@time_zone') == +09:00 ]]
    [[ $(temporal_sql "$target_port" 'SELECT @@time_zone') == -07:00 ]]
    temporal_sql "$source_port" 'CREATE DATABASE moments'
    for p in {0..6}; do
        fsp=
        if (( p )); then fsp=.${fraction:0:p}; fi
        temporal_sql "$source_port" "CREATE TABLE moments.t$p (
            id INT PRIMARY KEY, d DATE, wall DATETIME($p), span TIME($p),
            created_at TIMESTAMP($p) NULL DEFAULT '2010-01-01 01:02:03$fsp',
            updated_at TIMESTAMP($p) NULL DEFAULT CURRENT_TIMESTAMP($p) ON UPDATE CURRENT_TIMESTAMP($p)
            ) ENGINE=InnoDB;
            INSERT INTO moments.t$p VALUES
            (1,'2024-02-29','2024-03-01 00:00:00$fsp','-125:04:05$fsp','2024-03-01 00:00:00$fsp','2020-01-01 01:02:03$fsp'),
            (2,NULL,NULL,NULL,NULL,NULL),
            (3,'1000-01-01','1960-02-29 23:59:59$fsp','36:00:00$fsp','1999-12-31 23:59:59$fsp','2000-01-01 00:00:01$fsp'),
            (4,'9999-12-31','9999-12-31 23:59:59$fsp','-00:00:00$fsp','2030-01-01 01:01:01$fsp','2001-02-03 01:02:03$fsp')"
    done
    temporal_snapshot "$source_port" > "$work/utc-source"
    temporal_defaults "$source_port" > "$work/defaults"
    [[ $(wc -l < "$work/utc-source") -eq 35 ]]
    grep -Fq '1709218800.123456' "$work/utc-source"
    grep -Fq '1700000001.000000' "$work/defaults"
    tail -5 "$work/utc-source"
    cat "$work/defaults"
    for mode in serial parallel; do
        dir=$work/temporal-$mode
        threads=1
        if [[ $mode == parallel ]]; then
            threads=2
            temporal_dump "$dir" "$source_port" --threads 2 --allow-global-read-lock --split-primary-key
            [[ -s $dir/moments.t6.100001.native.sql ]]
        else
            temporal_dump "$dir" "$source_port"
        fi
        for file in "$dir"/moments.t*.native.sql; do
            grep -Fxq "SET SESSION time_zone='+00:00';" "$file"
        done
        "$loader" "$dir" --execute --port "$target_port" --login-path ci --threads "$threads"
        temporal_snapshot "$target_port" > "$work/utc-target"
        diff -u "$work/utc-source" "$work/utc-target"
        temporal_defaults "$target_port" > "$work/target-defaults"
        diff -u "$work/defaults" "$work/target-defaults"
        echo "$mode UTC comparison passed for 7 DDLs, 28 rows/chunks, epochs, defaults and ON UPDATE"
        temporal_sql "$target_port" 'DROP DATABASE moments'
    done
    for fault in zero timestamp invalid default expression generated invisible spatial; do
        case $fault in
            zero) ddl="(d DATE); INSERT INTO moments.bad VALUES ('0000-00-00')" ;;
            timestamp) ddl="(d TIMESTAMP NULL); INSERT INTO moments.bad VALUES ('0000-00-00 00:00:00')" ;;
            invalid) ddl="(d DATETIME); INSERT INTO moments.bad VALUES ('2023-02-29 00:00:00')" ;;
            default) ddl="(d DATE DEFAULT '2023-00-01')" ;;
            expression) ddl="(d DATE DEFAULT (CURRENT_DATE))" ;;
            generated) ddl="(d DATE, g DATE AS (d))" ;;
            invisible) ddl="(i INT, d TIMESTAMP INVISIBLE DEFAULT '0000-00-00 00:00:00')" ;;
            spatial) ddl="(d POINT)" ;;
        esac
        temporal_sql "$source_port" "SET sql_mode='ALLOW_INVALID_DATES'; CREATE TABLE moments.bad $ddl"
        if [[ $fault == spatial ]]; then
            # Plain POINT is supported. Round-trip it alongside the temporal tables
            # before testing an unsupported declaration on an empty table.
            temporal_sql "$source_port" 'INSERT INTO moments.bad VALUES (POINT(123.25,-37.5))'
            dir=$work/valid-point
            temporal_dump "$dir" "$source_port"
            "$loader" "$dir" --execute --port "$target_port" --login-path ci
            for p in "$source_port" "$target_port"; do
                temporal_sql "$p" 'SHOW CREATE TABLE moments.bad;
                    SELECT HEX(d), ST_SRID(d), ST_X(d), ST_Y(d) FROM moments.bad' > "$work/point-$p"
            done
            grep -Fq $'\t0\t123.25\t-37.5' "$work/point-$source_port"
            diff -u "$work/point-$source_port" "$work/point-$target_port"
            echo "POINT comparison passed for DDL, bytes, SRID 0 and coordinates"
            temporal_sql "$target_port" 'DROP DATABASE moments'
            temporal_sql "$source_port" 'DROP TABLE moments.bad; CREATE TABLE moments.bad (d POINT SRID 3857)'
        fi
        dir=$work/rejected-$fault
        if temporal_dump "$dir" "$source_port" 2>"$work/error"; then return 1; fi
        if [[ $fault == spatial ]]; then
            grep -F 'unsupported spatial declaration or SRID' "$work/error"
        else
            grep -E 'invalid temporal|unsupported type' "$work/error"
        fi
        [[ -f $dir/dump.partial && ! -f $dir/mydumper-rs.manifest ]]
        expected_error=dump.partial
        expect_failure "$loader" "$dir" --dry-run
        temporal_sql "$source_port" 'DROP TABLE moments.bad'
        echo "Rejected $fault"
    done
}
