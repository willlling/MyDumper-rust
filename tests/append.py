"""Exercise both directions between private MySQL 8.0 and 8.4 instances."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import hashlib
import os
from pathlib import Path
import shutil
import socket
import subprocess as sp
import sys
import tempfile
import time
from threading import Event

from connections import BIN, HOST, SECRET, Instance, certificates


@contextmanager
def server(version):
    # Local runs can use unpacked distributions. Only start new instances.
    if len(sys.argv) == 3:
        os.environ["PATH"] = paths[version] + os.pathsep + base
        with Instance("data" + version).start() as instance:
            yield instance.port
        return
    name = sp.check_output(["docker", "run", "--rm", "-d", "-p", "127.0.0.1::3306",
                            "-e", "MYSQL_ROOT_HOST=%", "-e", "MYSQL_ROOT_PASSWORD",
                            "mysql:" + version], text=True).strip()
    try:
        address = sp.check_output(["docker", "port", name, "3306/tcp"], text=True)
        assert address.startswith("127.0.0.1:")
        yield int(address.split(":")[1])
    finally:
        sp.run(["docker", "rm", "-f", name], check=True)


def sql(port, query):
    return sp.check_output(["mysql", "--no-defaults", "--protocol=TCP", "-h", HOST,
                            "-P", str(port), "-u", "root", "-BN"], text=True,
                           input=query, timeout=15, stderr=sp.PIPE, env=dict(os.environ, MYSQL_PWD=SECRET)).strip()


def load(port, dump="plain", error=None, user="root"):
    p = sp.run([BIN / "myloader-rs", dump, "--execute", "--port", str(port), "--append-native"],
               text=True, capture_output=True, timeout=30, env=dict(os.environ, MYLOADER_USER=user))
    assert SECRET not in p.stdout + p.stderr
    if error:
        assert p.returncode == 1 and error in p.stderr and not p.stdout, (p.stdout, p.stderr)
        assert "rolled back" not in p.stderr or "rolled back" in error, p.stderr
    else:
        assert p.returncode == 0 and "Append committed: 4 rows in 4 chunks" in p.stdout, p.stderr
    print((p.stdout + p.stderr).strip())


DDL = """
CREATE DATABASE shop CHARACTER SET utf8mb4 COLLATE utf8mb4_bin;
USE shop;
CREATE TABLE a(id BIGINT PRIMARY KEY AUTO_INCREMENT, v VARBINARY(20), ts TIMESTAMP(6)) ENGINE=InnoDB;
CREATE TABLE z(id INT PRIMARY KEY, v VARCHAR(20) UNIQUE) ENGINE=InnoDB;
CREATE TABLE empty_table(id INT PRIMARY KEY) ENGINE=InnoDB;
"""
ROWS = """
SET time_zone='+00:00';
SELECT id, HEX(v), ts FROM shop.a ORDER BY id;
SELECT id, HEX(v) FROM shop.z ORDER BY id;
SELECT * FROM shop.empty_table ORDER BY id;
"""
SIDE = "SELECT * FROM shop.local_only ORDER BY id; SELECT * FROM other.guard ORDER BY id;"
COUNTER = """SET SESSION information_schema_stats_expiry=0;
SELECT auto_increment FROM information_schema.tables WHERE table_schema='shop' AND table_name='a'"""


def packet(sock):
    header = sock.recv(4, socket.MSG_WAITALL)
    assert len(header) == 4
    size = int.from_bytes(header[:3], "little")
    data = sock.recv(size, socket.MSG_WAITALL)
    assert len(data) == size
    return header + data


def interrupt(port, commit):
    # Forward both streams. Pause after a successful INSERT or swallow the
    # server's COMMIT OK. The loader uses the unencrypted loopback protocol.
    error = "commit outcome unknown" if commit else "Rollback unconfirmed"
    with ThreadPoolExecutor(2) as pool, socket.socket() as listener:
        listener.bind((HOST, 0))
        listener.listen()
        listener.settimeout(10)
        done = pool.submit(load, listener.getsockname()[1], "plain", error)
        with listener.accept()[0] as client, socket.create_connection((HOST, port)) as upstream:
            client.settimeout(15)
            upstream.settimeout(15)

            intercept = Event()

            def forward():
                while True:
                    msg = packet(client)
                    if (msg[4:] == b"\x03COMMIT" if commit else msg[4:].startswith(b"\x03INSERT INTO ")):
                        intercept.set()
                        upstream.sendall(msg)
                        return
                    upstream.sendall(msg)

            sent = pool.submit(forward)
            # No client pipelining. After the selected command, the next
            # server packet is its OK. Synchronize before forwarding it.
            while True:
                msg = packet(upstream)
                if intercept.is_set():
                    sent.result()
                    assert msg[4] == 0
                    break
                client.sendall(msg)
            if not commit:
                load(port, error="restore lock unavailable")
                for ddl in ["ALTER TABLE shop.z ADD COLUMN drift INT",
                            "CREATE TRIGGER shop.escape BEFORE INSERT ON shop.z FOR EACH ROW INSERT INTO other.guard VALUES(2)"]:
                    try:
                        sql(port, "SET lock_wait_timeout=1; " + ddl)
                    except sp.CalledProcessError as e:
                        assert "ERROR 1205" in e.stderr, e.stderr
                    else:
                        raise AssertionError("DDL was not blocked")
        done.result()


def exercise(src, dst):
    def target(query):
        return sql(dst, query)

    sql(src, DDL + """
        SET time_zone='+00:00', sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO';
        INSERT INTO a VALUES(0,X'00FF','2024-04-01 01:02:03.123456'),(900,X'27FF005C','2024-04-01 01:02:03.000001');
        INSERT INTO z VALUES(2,'two'),(3,'three');
        ALTER TABLE a AUTO_INCREMENT=5000;
    """)
    for fmt in ("plain", "gzip", "zstd"):
        sp.run([BIN / "mydumper-rs", fmt, "--database", "shop", "--port", str(src),
                "--rows-per-file", "1", *([] if fmt == "plain" else ["--compress", fmt])], check=True)
    target("""
        CREATE DATABASE other; CREATE TABLE other.guard(id INT PRIMARY KEY);
        INSERT INTO other.guard VALUES(1),(9);
        CREATE USER 'limited'@'%' IDENTIFIED BY '""" + SECRET + """';
        GRANT SELECT, INSERT, REFERENCES, EVENT ON *.* TO 'limited'@'%';
    """)

    def reset():
        target("DROP DATABASE IF EXISTS shop;" + DDL + """
            CREATE TABLE local_only(id INT PRIMARY KEY);
            INSERT INTO local_only VALUES (4),(8);
            INSERT INTO a VALUES(1,X'01',NULL);
            INSERT INTO z VALUES(1,'one');
            INSERT INTO empty_table VALUES(7);
        """)

    reset()
    before = target(ROWS + SIDE)
    Path("client.cnf").write_text(f"[client]\nuser=root\npassword={SECRET}\nport={dst}\n")
    default = sp.run([BIN / "myloader-rs", "plain", "--execute", "--defaults-file", "client.cnf"],
                     text=True, capture_output=True, timeout=10)
    assert default.returncode == 1 and "visible user databases" in default.stderr, default.stderr
    assert target(ROWS + SIDE) == before
    expected = ("0\t00FF\t2024-04-01 01:02:03.123456\n1\t01\tNULL\n"
                "900\t27FF005C\t2024-04-01 01:02:03.000001\n"
                "1\t6F6E65\n2\t74776F\n3\t7468726565\n7\n4\n8\n1\n9")
    for fmt in ("plain", "gzip", "zstd"):
        load(dst, fmt)
        assert target(ROWS + SIDE) == expected
        assert target(COUNTER) == "901"
        reset()

    target("ALTER TABLE shop.z MODIFY v VARCHAR(21)")
    load(dst, error="definition mismatch: z. Append rolled back")
    assert target(ROWS + SIDE) == before and target(COUNTER) == "2"
    reset()
    target("ALTER TABLE shop.z ENGINE=MyISAM")
    load(dst, error="unsupported append table: z. Append rolled back")
    assert target(ROWS + SIDE) == before and target(COUNTER) == "2"
    reset()
    target("CREATE TRIGGER shop.escape BEFORE INSERT ON shop.a FOR EACH ROW INSERT INTO other.guard VALUES(2)")
    load(dst, error="direct global", user="limited")
    load(dst, error="unexpected trigger, routine, event, view or foreign key. Append rolled back")
    assert target(ROWS + SIDE) == before
    target("DROP TRIGGER shop.escape")
    target("CREATE TABLE other.child(id INT, FOREIGN KEY(id) REFERENCES shop.z(id))")
    load(dst, error="unexpected trigger, routine, event, view or foreign key. Append rolled back")
    assert target(ROWS + SIDE) == before
    target("DROP TABLE other.child")

    for definition, drop in [
        ("CREATE VIEW shop.extra AS SELECT * FROM shop.z", "DROP VIEW shop.extra"),
        ("CREATE PROCEDURE shop.extra() SELECT 1", "DROP PROCEDURE shop.extra"),
        ("CREATE EVENT shop.extra ON SCHEDULE EVERY 1 DAY DISABLE DO SELECT 1", "DROP EVENT shop.extra"),
    ]:
        target(definition)
        load(dst, error="unexpected trigger, routine, event, view or foreign key. Append rolled back")
        target(drop)
        assert target(ROWS + SIDE) == before and target(COUNTER) == "2"

    shutil.copytree("plain", "bad")
    last = sorted(Path("bad").glob("shop.z.*.native.sql"))[-1]
    old = last.read_bytes()
    last.write_bytes(old + b"COMMIT;\n")
    load(dst, "bad", "SHA-256 mismatch")
    manifest = Path("bad/mydumper-rs.manifest")
    def record(data):
        return f"{hashlib.sha256(data).hexdigest()} {len(data)} {last.name}"
    manifest.write_text(manifest.read_text().replace(record(old), record(last.read_bytes())))
    load(dst, "bad", "invalid native row")
    assert target(ROWS + SIDE) == before and target(COUNTER) == "2"

    first = sorted(Path("bad").glob("shop.z.*.native.sql"))[0]
    previous = record(last.read_bytes())
    last.write_bytes(first.read_bytes())
    manifest.write_text(manifest.read_text().replace(previous, record(last.read_bytes())))
    duplicate = f"{last.name}: MySQL error 1062. Append rolled back"
    load(dst, "bad", duplicate)
    assert target(ROWS + SIDE) == before and target(COUNTER) == "901"
    reset()
    # Last chunk conflicts after the other table and an earlier z chunk.
    key = int(old.split(b" VALUES (")[1].split(b",")[0])
    target(f"INSERT INTO shop.z VALUES({key},'original')")
    conflict = target(ROWS + SIDE)
    load(dst, error=duplicate)
    assert target(ROWS + SIDE) == conflict and target(COUNTER) == "901"
    reset()
    target("ALTER TABLE shop.a AUTO_INCREMENT=6000")
    target("GRANT TRIGGER ON *.* TO 'limited'@'%'")
    load(dst, user="limited")
    assert target(ROWS + SIDE) == expected and target(COUNTER) == "6000"
    reset()
    interrupt(dst, False)
    for _ in range(100):
        if target("SELECT IS_FREE_LOCK('myloader-rs.restore')") == "1":
            break
        time.sleep(.05)
    else:
        raise AssertionError("loader connection still active")
    assert target(ROWS + SIDE) == before
    interrupt(dst, True)
    assert target(ROWS + SIDE) == expected
    target("DROP DATABASE shop; DROP DATABASE other; DROP USER 'limited'@'%'")
    sql(src, "DROP DATABASE shop")


if __name__ == "__main__":
    assert len(sys.argv) in (1, 3)
    paths = dict(zip(("8.0", "8.4"), (str(Path(p).resolve()) for p in sys.argv[1:])))
    base = os.environ["PATH"]
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        os.umask(0o077)
        os.chdir(tmp)
        os.environ.update(HOME=tmp, MYSQL_TEST_LOGIN_FILE=tmp + "/.mylogin.cnf", MYSQL_ROOT_PASSWORD=SECRET,
                          MYLOADER_PASSWORD=SECRET, MYDUMPER_USER="root", MYDUMPER_PASSWORD=SECRET)
        if paths:
            certificates()
        with server("8.0") as a, server("8.4") as b:
            for port, version in [(a, "8.0"), (b, "8.4")]:
                for _ in range(90):
                    try:
                        actual = sql(port, "SELECT VERSION()")
                        assert actual.startswith(version + ".")
                        print(actual)
                        break
                    except sp.CalledProcessError:
                        time.sleep(1)
                else:
                    raise TimeoutError(version)
            for src, dst in [(a, b), (b, a)]:
                with tempfile.TemporaryDirectory(dir=tmp) as work:
                    os.chdir(work)
                    exercise(src, dst)
                    os.chdir(tmp)
                print("All append checks passed", src, "->", dst)
