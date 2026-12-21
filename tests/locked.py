"""Private socket-only server. Run with native mysqld on PATH or --docker 8.0|8.4."""
import argparse
import contextlib
import os
from pathlib import Path
import secrets
import shutil
import signal
import subprocess as sp
import tempfile
import time

BIN = Path("target/debug").resolve()
LOCK = "--lock-tables-ddl-frozen"
RESTORE = "--restore-locked-exclusive"


@contextlib.contextmanager
def server(work, version):
    sock = work / "s"
    base = Path("/private-db") if version else work
    args = ["mysqld", "--no-defaults", f"--datadir={base}/data",
            "--lower-case-table-names=0", "--secure-file-priv=NULL"]
    if version:
        args = ["docker", "run", "--rm", "--network=none", "--user", str(os.getuid()),
                "-v", f"{work}:{base}", "--entrypoint", "mysqld", f"mysql:{version}", *args[1:]]
    else:
        args.append(f"--basedir={Path(shutil.which('mysqld')).resolve().parents[1]}")
    sp.run([*args, "--initialize-insecure"], check=True)
    proc = sp.Popen([*args, "--skip-networking", "--mysqlx=OFF", f"--socket={base}/s",
                     f"--pid-file={base}/pid", f"--log-error={base}/error"])
    client = ["mysql", "--no-defaults", "-uroot", "-BN", "--skip-reconnect", f"--socket={sock}"]
    try:
        for _ in range(300):
            if proc.poll() is not None:
                raise RuntimeError((work / "error").read_text())
            if sock.exists() and not sp.run([*client, "-e", "SELECT VERSION()"],
                                            stderr=sp.DEVNULL).returncode:
                break
            time.sleep(.1)
        else:
            raise RuntimeError("startup timeout")
        yield client
    finally:
        if proc.poll() is None:
            sp.run([*client, "-e", "SHUTDOWN"], timeout=5)
            proc.wait(timeout=30)


def privileges(work, source, destination, admin):
    """Check a different empty target through an independent root connection."""
    def sql(statement):
        return sp.check_output(admin, input=statement.encode(), timeout=8)

    def dump(name):
        sp.run([BIN / "mydumper-rs", work / name, "--database", "pay_roll",
                "--socket", work / "s", "--rows-per-file", "10", LOCK, "20"],
               env=dict(os.environ, MYDUMPER_USER="root", MYDUMPER_PASSWORD=""),
               check=True, timeout=30)

    def restore(user, name="rows"):
        conf = destination / "client"
        conf.write_text(f"[client]\nuser={user}\npassword={password}\nsocket={destination}/s\n")
        conf.chmod(0o600)
        return sp.run([BIN / "myloader-rs", work / name, "--execute", "--defaults-file",
                       conf, RESTORE], capture_output=True, timeout=30)

    def rejected(user, reason=b"direct CREATE"):
        result = restore(user)
        assert result.returncode == 1 and reason in result.stderr, (user, result.stderr)
        assert sql("""SELECT COUNT(*) FROM information_schema.schemata
                     WHERE schema_name NOT IN ('mysql','sys','information_schema','performance_schema');
                     SELECT COUNT(*) FROM information_schema.tables
                     WHERE table_schema NOT IN ('mysql','sys','information_schema','performance_schema')""") == b"0\n0\n"

    sp.run([*source, "-e", """CREATE DATABASE pay_roll; USE pay_roll;
            CREATE TABLE i(n INT) ENGINE=InnoDB;
            CREATE TABLE m(n INT) ENGINE=MyISAM;
            CREATE TABLE z(n INT) ENGINE=MEMORY"""], check=True)
    dump("empty")
    sp.run([*source, "-e", """USE pay_roll; INSERT INTO i VALUES(1);
            INSERT INTO m VALUES(2),(2); INSERT INTO z VALUES(3)"""], check=True)
    dump("rows")
    sp.run([*source, "-e", "DROP DATABASE pay_roll"], check=True)

    password = secrets.token_hex(24)
    for user in ["no_insert", "no_create", "other_db", "role_only", "minimal", "mixed",
                 "wrong_case", "wildcard", "overlap", "empty_only"]:
        sql(f"""CREATE USER {user}@localhost IDENTIFIED BY '{password}';
                GRANT SELECT, REFERENCES ON *.* TO {user}@localhost""")
    sql(r"""GRANT CREATE ON *.* TO no_insert@localhost;
            GRANT INSERT ON *.* TO no_create@localhost;
            GRANT CREATE ON *.* TO other_db@localhost;
            GRANT INSERT ON payXroll.* TO other_db@localhost;
            GRANT CREATE, INSERT ON PAY_ROLL.* TO wrong_case@localhost;
            CREATE ROLE writer_role;
            GRANT CREATE, INSERT ON *.* TO writer_role;
            GRANT writer_role TO role_only@localhost;
            SET DEFAULT ROLE writer_role TO role_only@localhost;
            GRANT CREATE, INSERT ON `pay%`.* TO wildcard@localhost;
            GRANT CREATE ON `pay_roll`.* TO overlap@localhost;
            GRANT INSERT ON `pay\_roll`.* TO overlap@localhost;
            GRANT CREATE, INSERT ON `pay\_roll`.* TO minimal@localhost;
            GRANT CREATE ON *.* TO mixed@localhost;
            GRANT INSERT ON pay_roll.* TO mixed@localhost;
            GRANT CREATE ON `pay\_roll`.* TO empty_only@localhost""")
    for user in ["no_insert", "no_create", "other_db", "wrong_case", "role_only",
                 "wildcard", "overlap", "empty_only"]:
        rejected(user)
    sql("REVOKE REFERENCES ON *.* FROM minimal@localhost")
    rejected("minimal", b"full visibility")
    sql("GRANT REFERENCES ON *.* TO minimal@localhost; SET GLOBAL partial_revokes=ON")
    rejected("minimal", b"full visibility")
    sql("SET GLOBAL partial_revokes=OFF")

    for user in ["minimal", "mixed", "empty_only"]:
        empty = user == "empty_only"
        result = restore(user, "empty" if empty else "rows")
        assert result.returncode == 0, (user, result.stderr)
        assert sql("""USE pay_roll; SELECT n FROM i; SELECT n FROM m; SELECT n FROM z""") == (
            b"" if empty else b"1\n2\n2\n3\n")
        sql("DROP DATABASE pay_roll")
    print("direct grants verified before DDL, independent target stayed empty on rejection")


def exercise(work, client):
    def sql(statement):
        return sp.check_output(client, input=statement.encode(), timeout=8)

    def run(cmd, fail=False):
        p = sp.run(cmd, capture_output=True, timeout=45)
        assert p.returncode == int(fail), (cmd, p.stdout, p.stderr)
        return p.stdout + p.stderr

    password = secrets.token_hex(24)
    conf = work / "client"
    conf.write_text(f"[client]\nuser=backup\npassword={password}\nsocket={work}/s\n")
    conf.chmod(0o600)
    conn = ["--defaults-file", conf]
    sql(f"""CREATE USER backup@localhost IDENTIFIED BY '{password}';
        GRANT ALL ON *.* TO backup@localhost;
        CREATE DATABASE side;
        CREATE TABLE side.live(n int);
        CREATE DATABASE mix COLLATE utf8mb4_bin;
        USE mix;
        CREATE TABLE i(id INT PRIMARY KEY, v INT) ENGINE=InnoDB;
        INSERT INTO i VALUES(1,7);
        CREATE TABLE m(n INT, v VARBINARY(12), c VARCHAR(20) DEFAULT 'abc', KEY k(n))
          ENGINE=MyISAM COMMENT='disk';
        INSERT INTO m VALUES(4,X'00FF','中文'),(4,X'00FF','中文'),(NULL,NULL,NULL);
        CREATE TABLE z(n INT, v VARCHAR(200), KEY h USING HASH(n)) ENGINE=MEMORY;
        INSERT INTO z VALUES(3,'a'),(3,'a'),(NULL,NULL);
        CREATE TABLE empty_disk LIKE m;
        CREATE TABLE empty_ram LIKE z;""")

    def dump(name, *flags, rows=1000):
        return [BIN / "mydumper-rs", work / name, "--database", "mix", *conn,
                "--rows-per-file", str(rows), *flags]

    def load(name, *flags):
        return [BIN / "myloader-rs", work / name, "--execute", *conn, *flags]

    def unsealed(name):
        assert (work / name / "dump.partial").exists()
        assert not (work / name / "mydumper-rs.manifest").exists()
        run(load(name, RESTORE), True)

    for i, flags in enumerate([[], ["--no-locks"], ["--backup-lock"],
                               ["--threads", "2", "--allow-global-read-lock"]]):
        run(dump(f"default{i}", *flags), True)
        unsealed(f"default{i}")
    for i, flags in enumerate([[LOCK, "0"], [LOCK, "61"], [LOCK, "3", "--no-locks"],
                               [LOCK, "5", "--threads", "2", "--allow-global-read-lock"]]):
        run(dump(f"bad{i}", *flags), True)
        assert not (work / f"bad{i}").exists()

    sql("CREATE VIEW mix.unsupported AS SELECT * FROM mix.i")
    run(dump("view", LOCK, "10"), True)
    unsealed("view")
    sql("DROP VIEW mix.unsupported")
    # An InnoDB writer has finished its UPDATE but has not committed.
    with sp.Popen([*client, "--unbuffered"], stdin=sp.PIPE, stdout=sp.PIPE) as holder:
        holder.stdin.write(b"BEGIN; UPDATE mix.i SET v=8; SELECT 123;\n")
        holder.stdin.flush()
        assert holder.stdout.readline() == b"123\n"
        start = time.monotonic()
        assert b"timed out" in run(dump("wait", LOCK, "1"), True)
        assert time.monotonic() - start < 5
        unsealed("wait")
        assert holder.communicate(b"ROLLBACK; SELECT 456;\n", timeout=5)[0] == b"456\n"

    # Deliberately violate the freeze during lock acquisition. The owner
    # must re-enumerate the schema after the final lock becomes available.
    with sp.Popen([*client, "--unbuffered"], stdin=sp.PIPE, stdout=sp.PIPE) as holder:
        holder.stdin.write(b"LOCK TABLES mix.z WRITE; SELECT 123;\n")
        holder.stdin.flush()
        assert holder.stdout.readline() == b"123\n"
        with sp.Popen(dump("changed", LOCK, "10"), stderr=sp.PIPE) as p:
            for _ in range(60):
                if sql("""SELECT COUNT(*) FROM performance_schema.metadata_locks
                          WHERE object_schema='mix' AND object_name='z'
                          AND lock_type='SHARED_READ_ONLY' AND lock_status='PENDING'""") == b"1\n":
                    break
                time.sleep(.02)
            else:
                raise AssertionError("export never waited for the final table")
            sql("CREATE TABLE mix.late(n INT) ENGINE=MEMORY")
            holder.communicate(b"UNLOCK TABLES;\n", timeout=5)
            assert b"inventory changed" in p.communicate(timeout=5)[1]
            assert p.returncode == 1
        unsealed("changed")
        sql("DROP TABLE mix.late; UPDATE mix.i SET v=v")

    sql("""CREATE TABLE mix.a(n INT, v VARBINARY(512)) ENGINE=MyISAM;
        INSERT INTO mix.a SELECT 1,REPEAT('x',512) FROM information_schema.columns a
        CROSS JOIN information_schema.columns b LIMIT 30000""")
    for name, seconds in [("blocking", "30"), ("expired", "1"), ("io", "30"), ("crash", "30")]:
        p = sp.Popen(dump(name, LOCK, seconds), stdout=sp.PIPE, stderr=sp.PIPE)
        try:
            deadline = time.monotonic() + 5
            while not (work / name / "mix.a.00000.locked.native.sql").exists():
                assert p.poll() is None and time.monotonic() < deadline
                time.sleep(.002)
            p.send_signal(signal.SIGSTOP)
            try:
                if name == "crash":
                    p.kill()
                elif name == "expired":
                    time.sleep(1.2)
                elif name == "io":
                    (work / name / "mix.z-schema.locked.native.sql").touch()
                else:
                    writers = [sp.Popen([*client, "-e", f"INSERT INTO mix.{t} VALUES {values}"])
                               for t, values in [("i", "(2,9)"), ("m", "(9,NULL,NULL)"), ("z", "(9,NULL)")]]
                    sql("INSERT INTO side.live VALUES (1)")
                    for _ in range(50):
                        if sql("""SELECT COUNT(DISTINCT owner_thread_id)
                            FROM performance_schema.metadata_locks WHERE object_schema='mix'
                            AND lock_status='PENDING'""") == b"3\n":
                            break
                        time.sleep(.03)
                    else:
                        raise AssertionError("not all three writers blocked")
                    assert all(w.poll() is None for w in writers)
            finally:
                if name != "crash":
                    p.send_signal(signal.SIGCONT)
            out, err = p.communicate(timeout=35)
            if name == "blocking":
                assert p.returncode == 0, err
                assert all(w.wait(timeout=5) == 0 for w in writers)
                assert b"i: 1 rows" in out and b"m: 3 rows" in out and b"z: 3 rows" in out
                assert sql("SELECT * FROM side.live") == b"1\n"
            else:
                assert p.returncode == (-signal.SIGKILL if name == "crash" else 1), err
                if name == "expired":
                    assert b"timed out" in err
                unsealed(name)
                sql("UPDATE mix.i SET v=v+1")
        finally:
            if p.poll() is None:
                p.kill()
                p.wait()
    print("three blocked writers, independent schema, timeout and I/O release verified")
    sql("DROP TABLE mix.a; DROP DATABASE side")
    for _ in range(6):
        sql("INSERT INTO mix.z SELECT * FROM mix.z")

    def contents():
        # SHOW CREATE may expand inherited charset on replay. Compare the
        # catalog independently before normalizing that redundant spelling.
        cols = sql("""SELECT table_name,column_name,column_type,is_nullable,column_default,
                   character_set_name,collation_name,extra FROM information_schema.columns
                   WHERE table_schema='mix' ORDER BY table_name,ordinal_position""")
        report = sql("SHOW CREATE DATABASE mix; USE mix; SHOW TABLES;" + "".join(
            f"SHOW CREATE TABLE {t}; SELECT * FROM {t} ORDER BY {order};"
            for t, order in [("i", "1"), ("m", "1,2,3"), ("z", "1,2"),
                             ("empty_disk", "1"), ("empty_ram", "1")]))

        return cols + report.replace(b" CHARACTER SET utf8mb4 COLLATE utf8mb4_bin",
                                     b" COLLATE utf8mb4_bin")

    before = contents()
    for mode in ["plain", "gzip", "zstd"]:
        flags = [] if mode == "plain" else ["--compress", mode]
        sql("SET GLOBAL log_output='TABLE'; TRUNCATE mysql.general_log; SET GLOBAL general_log=1")
        run(dump(mode, *flags, LOCK, "20", rows=100))
        sql("SET GLOBAL general_log=0")
        statements = sql("""SELECT argument FROM mysql.general_log WHERE thread_id IN
                         (SELECT thread_id FROM mysql.general_log WHERE argument LIKE 'LOCK TABLES%')
                         ORDER BY event_time""").splitlines()
        lock = b"LOCK TABLES " + b",".join(b"`mix`.`" + t + b"` READ"
                                          for t in b"empty_disk empty_ram i m z".split())
        start = statements.index(lock)
        end = statements.index(b"UNLOCK TABLES")
        assert not any(b"CONSISTENT SNAPSHOT" in q or b"READ LOCAL" in q for q in statements)
        reads = statements[start + 1:end]
        assert b"SELECT `id`,`v` FROM `mix`.`i` FOR SHARE" in reads
        assert b"SELECT `n`,`v`,`c` FROM `mix`.`m`" in reads
        assert b"SELECT `n`,`v` FROM `mix`.`z`" in reads
        run([BIN / "myloader-rs", work / mode, RESTORE])
        run(load(mode, RESTORE), True)  # occupied
        sql("DROP DATABASE mix")
        for opts in [[], ["--batch-native"], ["--resume", work / "receipt"],
                     ["--resumable", work / "receipt"], ["--foreign-keys"],
                     ["--append-native"], ["--append-native", RESTORE],
                     ["--batch-native", RESTORE], ["--threads", "2", RESTORE]]:
            run(load(mode, *opts), True)
        assert not sql("SHOW DATABASES LIKE 'mix'")
        run(load(mode, RESTORE))
        after = contents()
        if after != before:
            import difflib
            raise AssertionError(list(difflib.diff_bytes(difflib.unified_diff, before.splitlines(), after.splitlines()))[:18])
        print(mode, "DDL and every row match")
    sql("DROP DATABASE mix; SET GLOBAL max_heap_table_size=16384")
    assert b"Discard" in run(load("plain", RESTORE), True)
    assert int(sql("SELECT COUNT(*) FROM mix.m")) == 4
    assert 0 < int(sql("SELECT COUNT(*) FROM mix.z")) < 256
    run(load("plain", RESTORE), True)
    print("partial MEMORY failure retained writes and retry was rejected")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--docker", choices=["8.0", "8.4"])
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        os.environ.update(HOME=tmp, MYSQL_TEST_LOGIN_FILE=str(root / "absent"))
        os.environ.pop("MYSQL_PWD", None)
        version = parser.parse_args().docker
        with server(root, version) as mysql:
            with tempfile.TemporaryDirectory() as target:
                destination = Path(target).resolve()
                with server(destination, version) as admin:
                    privileges(root, mysql, destination, admin)
            exercise(root, mysql)
