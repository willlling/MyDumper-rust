"""Private MySQL pair only. Run after cargo build --locked, see docs/selection.md."""
import argparse
import contextlib
import os
from pathlib import Path
import signal
import subprocess as sp
import tempfile
import time

from resume import ENV, HOST, PASSWORD, reject, server, sql


@contextlib.contextmanager
def instance(data, version):
    if not version:
        with server(data) as port:
            yield port
        return
    container = sp.check_output([
        "docker", "run", "-d", "--rm", "-e", "MYSQL_ROOT_PASSWORD",
        "-e", "MYSQL_ROOT_HOST=%", "-p", "127.0.0.1::3306", "mysql:" + version,
    ], env=dict(ENV, MYSQL_ROOT_PASSWORD=PASSWORD), text=True).strip()
    try:
        addr = sp.check_output(["docker", "port", container, "3306/tcp"], text=True)
        host, number = addr.strip().split(":")
        assert host == HOST
        port = int(number)
        for _ in range(90):
            try:
                assert sql(port, "SELECT VERSION()").startswith(version + ".")
                break
            except sp.CalledProcessError:
                time.sleep(1)
        else:
            raise RuntimeError("private server did not start")
        yield port
    finally:
        sp.run(["docker", "rm", "-f", container], check=True)


DUMPER = "target/debug/mydumper-rs"
LOADER = "target/debug/myloader-rs"
DATABASES = """SELECT schema_name FROM information_schema.schemata
 WHERE schema_name NOT IN ('mysql','sys','information_schema','performance_schema')
 ORDER BY schema_name"""
TABLES = """SELECT CONCAT(table_schema,'.',table_name) FROM information_schema.tables
 WHERE table_schema NOT IN ('mysql','sys','information_schema','performance_schema')
 ORDER BY table_schema,table_name"""
KEEP = ["east.empty_t", "east.items", "west.items"]
SKIP = ["east.local_t", "west.local_t"]
ALL = sorted(KEEP + SKIP)
INCLUDE = ["--include-tables", ",".join(KEEP)]
EXCLUDE = ["--exclude-tables", ",".join(SKIP)]


def fixture(port):
    sql(port, """
    CREATE DATABASE east CHARACTER SET utf8mb4;
    CREATE DATABASE west CHARACTER SET utf8mb4;
    CREATE DATABASE side;
    CREATE TABLE east.items(id INT PRIMARY KEY, epoch INT, payload VARBINARY(512)) ENGINE=InnoDB;
    CREATE TABLE west.items LIKE east.items;
    CREATE TABLE east.empty_t LIKE east.items;
    CREATE TABLE east.local_t LIKE east.items;
    CREATE TABLE west.local_t LIKE east.items;
    CREATE TABLE side.items LIKE east.items;
    INSERT INTO east.items VALUES(0,10,X'00FF'),(1,10,NULL);
    INSERT INTO west.items VALUES(0,10,X'AB00'),(1,10,X'');
    INSERT INTO east.local_t VALUES(3,11,'east');
    INSERT INTO west.local_t VALUES(4,12,'west');
    INSERT INTO side.items VALUES(5,13,'side');
    INSERT INTO east.items WITH RECURSIVE n(i) AS
      (SELECT 2 UNION ALL SELECT i+1 FROM n WHERE i<1000)
      SELECT i,10,REPEAT(CHAR(i%128),512) FROM n;
    """)


def contents(port, names):
    return {name: sql(port, f"SHOW CREATE TABLE {name};"
                      f"SELECT id,epoch,HEX(payload) FROM {name} ORDER BY id") for name in names}


def run(cmd):
    return sp.check_output(cmd, env=ENV, text=True, timeout=90)


def concurrent(src, path, cmd):
    # Stop only our own exporter after a row was streamed but before
    # the second table is described. The update must commit while paused.
    with sp.Popen(cmd, env=ENV) as proc:
        try:
            deadline = time.monotonic() + 30
            while not (path / "east.items.00000.native.sql").exists():
                assert proc.poll() is None and time.monotonic() < deadline
                time.sleep(.001)
            proc.send_signal(signal.SIGSTOP)
            assert os.WIFSTOPPED(os.waitpid(proc.pid, os.WUNTRACED)[1])
            assert not (path / "west.items-schema.native.sql").exists()
            assert sql(src, """SELECT COUNT(*) FROM performance_schema.metadata_locks
                WHERE object_type='BACKUP LOCK' AND lock_status='GRANTED'""") == "1"
            sql(src, """START TRANSACTION; UPDATE east.items SET epoch=20;
                       UPDATE west.items SET epoch=20; COMMIT""")
        finally:
            proc.send_signal(signal.SIGCONT)
        assert proc.wait(timeout=60) == 0


def check(src, dst, base):
    print("versions", sql(src, "SELECT VERSION()"), sql(dst, "SELECT VERSION()"))
    fixture(src)
    credentials = base / "client"
    credentials.write_text(f"[client]\nuser=root\npassword={PASSWORD}\n")
    credentials.chmod(0o600)

    def dump(path, *filters, codec="plain", db="west,east"):
        opts = [] if codec == "plain" else ["--compress", codec]
        return [DUMPER, path, "--databases", db, *filters, "--port", str(src),
                "--rows-per-file", "31", *opts, "--backup-lock"]

    def restore(path):
        return [LOADER, path, "--execute", "--defaults-file", credentials,
                "--port", str(dst), "--batch-native", "--threads", "2"]

    def released():
        sql(src, "SET lock_wait_timeout=3; CREATE TABLE side.probe(i INT); DROP TABLE side.probe")

    side = contents(src, SKIP + ["side.items"])
    for codec, filters, names in [("plain", INCLUDE, KEEP), ("gzip", EXCLUDE, KEEP),
                                  ("zstd", [], ALL)]:
        expected = contents(src, names)
        path = base / codec
        cmd = dump(path, *filters, codec=codec)
        if codec == "plain":
            concurrent(src, path, cmd)
            assert sql(src, "SELECT epoch FROM east.items WHERE id=0;"
                       "SELECT epoch FROM west.items WHERE id=0") == "20\n20"
        else:
            print(run(cmd))
        released()
        assert "SHA-256 verified" in run([LOADER, path, "--dry-run"])
        assert not (path / "dump.partial").exists()
        chunk = next(path.glob("west.items.00000.native.sql*"))
        original = chunk.read_bytes()
        chunk.write_bytes(original[:-1])
        reject(restore(path), "SHA-256 mismatch")
        assert sql(dst, DATABASES) == ""
        chunk.write_bytes(original)
        sql(dst, "CREATE DATABASE west; CREATE TABLE west.guard_t(i INT); INSERT INTO west.guard_t VALUES(9)")
        reject(restore(path), "refusing restore")
        assert sql(dst, DATABASES) == "west" and sql(dst, "SELECT * FROM west.guard_t") == "9"
        sql(dst, "DROP DATABASE west")
        run(restore(path))
        assert sql(dst, DATABASES) == "east\nwest"
        assert sql(dst, TABLES).splitlines() == names
        assert contents(dst, names) == expected
        assert contents(src, SKIP + ["side.items"]) == side
        sql(dst, "DROP DATABASE east; DROP DATABASE west")
        print(codec, names, "all rows and DDL match")

    for n, args in enumerate([["--include-tables", "east.items"], INCLUDE + EXCLUDE,
                              ["--exclude-tables", "east.*"], ["--include-tables", "../x"]]):
        path = base / f"invalid{n}"
        reject(dump(path, *args), "")
        assert not path.exists()
    for n, (filters, error) in enumerate([
            (["--include-tables", "east.items,west.missing"], "unknown table"),
            (["--exclude-tables", "west.ITEMS"], "unknown table"),
            (["--exclude-tables", "west.items,west.local_t"], "empty selection")]):
        path = base / f"missing{n}"
        reject(dump(path, *filters), error)
        assert (path / "dump.partial").exists() and not (path / "mydumper-rs.manifest").exists()
        reject(restore(path), "dump.partial")
        released()

    for n, (create, drop, error) in enumerate([
            ("CREATE VIEW west.v AS SELECT * FROM west.items", "DROP VIEW west.v", "unsupported"),
            ("CREATE TABLE side.child(i INT,"
             "FOREIGN KEY(i) REFERENCES east.items(id))", "DROP TABLE side.child", "incoming"),
            ("CREATE TABLE west.bad(i INT) ENGINE=MyISAM", "DROP TABLE west.bad", "unsupported")]):
        sql(src, create)
        reject(dump(base / f"object{n}", *INCLUDE), error)
        released()
        sql(src, drop)

    # A failure after the first database has streamed rows must not publish.
    sql(src, "CREATE TABLE west.z_bad(v FLOAT(10,2)) ENGINE=InnoDB")
    late = base / "late"
    reject(dump(late), "unsupported native")
    assert (late / "east.items.00000.native.sql").exists()
    assert (late / "dump.partial").exists() and not (late / "mydumper-rs.manifest").exists()
    reject(restore(late), "dump.partial")
    released()
    sql(src, "DROP TABLE west.z_bad")

    sql(dst, f"CREATE USER 'limited'@'%' IDENTIFIED BY '{PASSWORD}';"
             "GRANT SELECT,CREATE,INSERT ON east.* TO 'limited'@'%'; CREATE DATABASE west")
    limited = base / "limited.cnf"
    limited.write_text(credentials.read_text().replace("user=root", "user=limited"))
    limited.chmod(0o600)
    cmd = restore(base / "plain")
    cmd[cmd.index(credentials)] = limited
    reject(cmd, "direct global")
    assert sql(dst, DATABASES) == "west"
    sql(dst, "DROP DATABASE west")

    sql(src, f"CREATE USER 'limited'@'%' IDENTIFIED BY '{PASSWORD}';"
             "GRANT SELECT,TRIGGER,EVENT ON east.* TO 'limited'@'%'")
    result = sp.run(dump(base / "limited"), env=dict(ENV, MYDUMPER_USER="limited"),
                    text=True, capture_output=True, timeout=15)
    assert result.returncode == 1 and "direct global" in result.stderr
    assert sql(dst, DATABASES) == ""
    one = base / "filtered"
    run(dump(one, "--exclude-tables", "west.local_t", db="west"))
    run(restore(one))
    assert sql(dst, TABLES) == "west.items"
    assert contents(dst, ["west.items"]) == contents(src, ["west.items"])
    sql(dst, "DROP DATABASE west")
    single = base / "single"
    run([DUMPER, single, "--database", "west", "--port", str(src), "--rows-per-file", "2"])
    run(restore(single))
    assert sql(dst, TABLES).splitlines() == ["west.items", "west.local_t"]
    assert contents(dst, ["west.items", "west.local_t"]) == contents(src, ["west.items", "west.local_t"])
    print("scope, unsupported catalogs, grants, conflicts, lock release, corruption and single DB passed")


parser = argparse.ArgumentParser()
parser.add_argument("--docker", choices=("8.0", "8.4"))
version = parser.parse_args().docker
with tempfile.TemporaryDirectory() as work:
    root = Path(work)
    ENV.update(HOME=work, MYSQL_TEST_LOGIN_FILE=str(root / ".mylogin.cnf"))
    with instance(root / "src", version) as source, instance(root / "dst", version) as target:
        check(source, target, root)
