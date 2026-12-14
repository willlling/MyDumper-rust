"""Run after cargo build --locked. Only launches private, disposable MySQL 8 servers."""
import contextlib
import gzip
import hashlib
import os
from pathlib import Path
import secrets
import select
import shutil
import socket
import subprocess as sp
import tempfile
import time

HOST = "127.0.0.1"
PASSWORD = secrets.token_hex(24)
ENV = dict(os.environ, MYSQL_PWD=PASSWORD, MYDUMPER_USER="root",
           MYDUMPER_PASSWORD=PASSWORD, MYLOADER_USER="loader", MYLOADER_PASSWORD=PASSWORD)


def listener():
    sock = socket.socket()
    sock.bind((HOST, 0))
    sock.listen()
    sock.settimeout(10)
    return sock


def sql(port, query):
    return sp.check_output(["mysql", "--no-defaults", "--protocol=TCP", "-h", HOST,
                            "-P", str(port), "-u", "root", "-BN"],
                           input=query, env=ENV, text=True, timeout=10).strip()


@contextlib.contextmanager
def server(data, zone="+00:00"):
    with listener() as sock:
        port = sock.getsockname()[1]
    args = ["mysqld", "--no-defaults", f"--datadir={data}", f"--default-time-zone={zone}", "--mysqlx=OFF",
            "--performance-schema=ON",
            f"--port={port}", "--bind-address=127.0.0.1", "--socket=local.sock",
            "--secure-file-priv=NULL", "--log-error=server.log"]
    init = data.parent / "init.sql"
    init.write_text(f"ALTER USER 'root'@'localhost' IDENTIFIED BY '{PASSWORD}';\n")
    if not data.exists():
        sp.run(args + ["--initialize-insecure"], check=True)
        args.append(f"--init-file={init}")
    proc = sp.Popen(args)
    try:
        for _ in range(200):
            if proc.poll() is not None:
                raise RuntimeError((data / "server.log").read_text())
            if (data / "local.sock").exists():
                try:
                    with socket.create_connection((HOST, port), timeout=1):
                        break
                except OSError:
                    pass
            time.sleep(.1)
        else:
            raise RuntimeError("startup timeout")
        assert sql(port, "SELECT VERSION()").startswith("8.")
        yield port
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=30)


def command(port, mode="--resume", dump="dump", receipt="receipt"):
    return ["target/debug/myloader-rs", work / dump, "--execute", "--port",
            str(port), mode, work / receipt]


def reject(args, message):
    result = sp.run(args, env=ENV, capture_output=True, text=True, timeout=10)
    assert result.returncode == 1 and message in result.stderr, result


def packet(sock):
    def read(n):
        data = bytearray()
        while len(data) < n:
            part = sock.recv(n - len(data))
            if not part:
                raise EOFError
            data.extend(part)
        return data
    header = read(4)
    return header + read(int.from_bytes(header[:3], "little"))


def disconnect(port, fault, change=None, *, committed=1):
    # No driver hooks. Relay unencrypted small MySQL packets, then withhold
    # the request or its actual OK response on this connection only.
    with listener() as proxy:
        args = command(proxy.getsockname()[1],
                       "--resumable" if fault in ("mid", "ddl") else "--resume",
                       receipt="partial" if fault == "ddl" else "receipt")
        with sp.Popen(args, env=ENV, stderr=sp.PIPE, text=True) as loader:
            client, _ = proxy.accept()
            with client, socket.create_connection((HOST, port)) as upstream:
                # Connection starts only after Plan::scan has completed.
                if change:
                    change()
                commits = inserts = 0
                while True:
                    ready, _, _ = select.select([client, upstream], [], [], 10)
                    assert ready, "relay timeout"
                    if upstream in ready:
                        client.sendall(packet(upstream))
                        continue
                    msg = packet(client)
                    if change and b"INSERT INTO `bag`" in msg:
                        inserts += 1
                    if change and msg[4] == 3 and msg.endswith(b"ROLLBACK"):
                        upstream.sendall(msg)
                        reply = packet(upstream)
                        assert reply[4] == 0
                        client.sendall(reply)
                        break
                    if fault == "ddl" and b"CREATE TABLE `bag`" in msg:
                        break
                    if fault == "mid" and commits == committed and b"INSERT INTO `bag`" in msg:
                        upstream.sendall(msg)
                        assert packet(upstream)[4] == 0
                        reject(command(port), "lock unavailable")
                        break
                    if msg[4] == 3 and msg.endswith(b"COMMIT"):
                        commits += 1
                        if fault == "before":
                            break
                        if fault == "after":
                            upstream.sendall(msg)
                            assert packet(upstream)[4] == 0
                            break
                    upstream.sendall(msg)
            error = loader.communicate(timeout=10)[1]
            assert loader.returncode == 1, error
            if change:
                assert fault in error, error
                if fault == "input changed":
                    assert inserts == 2
                print(f"{fault} rolled back after {inserts} INSERTs")
            if fault in ("before", "after"):
                assert "unknown commit outcome" in error, error
    for _ in range(100):
        if sql(port, "SELECT IS_FREE_LOCK('myloader-rs.restore')") == "1":
            return
        time.sleep(.05)
    raise RuntimeError("lock not released")


BAG = "SELECT HEX(v),COUNT(*) FROM demo.bag GROUP BY v ORDER BY v"
LEDGER = "SELECT seq,CONVERT(name USING utf8mb4),n FROM _myloader_rs_v1.chunks WHERE seq>0 ORDER BY seq"


def account(port):
    sql(port, f"CREATE USER 'loader'@'localhost' IDENTIFIED BY '{PASSWORD}';"
              "GRANT SHOW DATABASES ON *.* TO 'loader'@'localhost';"
              "GRANT CREATE,SELECT,INSERT ON demo.* TO 'loader'@'localhost';"
              r"GRANT CREATE,SELECT,INSERT ON `\_myloader\_rs\_v1`.* TO 'loader'@'localhost';")


@contextlib.contextmanager
def reseal(chunk, data):
    manifest = chunk.parent / "mydumper-rs.manifest"
    saved = manifest.read_text()
    original = chunk.read_bytes()

    def entry(buf):
        return f"{hashlib.sha256(buf).hexdigest()} {len(buf)} {chunk.name}\n"

    assert entry(original) in saved
    try:
        chunk.write_bytes(data)
        manifest.write_text(saved.replace(entry(original), entry(data)))
        yield
    finally:
        chunk.write_bytes(original)
        manifest.write_text(saved)


BAG_STATE = BAG + "; SELECT id FROM demo.ids ORDER BY id; SELECT v FROM demo.empty_table ORDER BY v"
TIME_STATE = "SELECT * FROM demo.a; SELECT * FROM demo.bag ORDER BY d; SELECT * FROM demo.z"


def unchanged_on_rejection(port, case, message, tables=BAG_STATE):
    def state():
        writes = sql(port, """SELECT OBJECT_SCHEMA,OBJECT_NAME,COUNT_WRITE
            FROM performance_schema.table_io_waits_summary_by_table
            WHERE OBJECT_SCHEMA IN ('demo','_myloader_rs_v1') AND COUNT_WRITE > 0
            ORDER BY OBJECT_SCHEMA,OBJECT_NAME""")
        assert "_myloader_rs_v1" in writes and "demo" in writes
        return sql(port, LEDGER), sql(port, UTC + tables), writes

    before = state()
    result = sp.run(command(port), env=ENV, capture_output=True, text=True, timeout=10)
    assert result.returncode == 1 and not result.stdout
    assert result.stderr == f"error: {message}\n", result.stderr
    assert state() == before
    print(f"rejected {case}: {len(before[0].splitlines())} committed chunks, no writes")


def partial_changes(port):
    # First explicit resume. The second bag chunk must not be appended even
    # when an unexpected row is in a table later in the plan.
    sql(port, "UPDATE demo.bag SET v='changed' WHERE v='a' LIMIT 1")
    unchanged_on_rejection(port, "changed value", "target row content mismatch: bag")
    sql(port, "UPDATE demo.bag SET v='a' WHERE v='changed'")
    sql(port, "INSERT INTO demo.ids VALUES (42)")
    unchanged_on_rejection(port, "unrecorded row", "target row count mismatch: ids")
    sql(port, "DELETE FROM demo.ids; INSERT INTO demo.empty_table VALUES (1)")
    unchanged_on_rejection(port, "empty table insert", "target row count mismatch: empty_table")
    sql(port, "DELETE FROM demo.empty_table")


def completed_changes(port):
    sql(port, "DELETE FROM demo.ids WHERE id=1; INSERT INTO demo.ids VALUES (2)")
    unchanged_on_rejection(port, "replaced key", "target row content mismatch: ids")
    sql(port, "UPDATE demo.ids SET id=1 WHERE id=2")
    sql(port, "UPDATE demo.bag SET v=X'' WHERE v IS NULL")
    unchanged_on_rejection(port, "NULL to empty", "target row content mismatch: bag")
    sql(port, "UPDATE demo.bag SET v=NULL WHERE v=X''")
    # Same distinct values and parity, different multiplicities.
    sql(port, "UPDATE demo.bag SET v='b' WHERE v='a' LIMIT 2")
    unchanged_on_rejection(port, "duplicate counts", "target row content mismatch: bag")
    sql(port, """DELETE FROM demo.bag;
        INSERT INTO demo.bag VALUES ('b'),('b'),(NULL),(NULL),('a'),('a'),('a')""")
    sp.run(command(port), env=ENV, check=True)


def boundary_sample(options):
    with server(work / "wide_source") as source:
        sql(source, """CREATE DATABASE demo;
            CREATE TABLE demo.wide(i BIGINT, u BIGINT UNSIGNED, d DECIMAL(40,12),
              c CHAR(8), t TEXT, v VARCHAR(20), b BINARY(5), payload LONGBLOB)
              ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
            INSERT INTO demo.wide VALUES
              (-9223372036854775808,18446744073709551615,-123456789012345678901.010000000001,
               'hi ',X'f09f9880000d0a275c2c',X'',X'ff00',REPEAT(X'00ff',524288));
            SET SESSION cte_max_recursion_depth=4096;
            INSERT INTO demo.wide WITH RECURSIVE r(i) AS
              (SELECT 1 UNION ALL SELECT i+1 FROM r WHERE i<4096)
              SELECT i,i,i/10,NULL,'text','a ',NULL,X'' FROM r""")
        sp.run(["target/debug/mydumper-rs", work / "wide", "--database", "demo",
                "--port", str(source), "--rows-per-file", "128", *options], env=ENV, check=True)
    with server(work / "wide_target") as port:
        account(port)

        def run(mode):
            return sp.run(command(port, mode, "wide", "wide_receipt"), env=ENV,
                          text=True, capture_output=True, timeout=60)

        run("--resumable").check_returncode()
        start = time.monotonic()
        result = run("--resume")
        result.check_returncode()
        assert "33 already committed" in result.stdout
        print(f"4097 rows, 33 chunks, 1 MiB blob, retry {time.monotonic()-start:.3f}s")
        for change in ["d=d+0.000000000001", "payload=CONCAT(X'01',SUBSTR(payload,2))",
                       "t=LOWER('TEXT')"]:
            sql(port, f"UPDATE demo.wide SET {change} WHERE i<0")
            result = run("--resume")
            assert result.returncode == 1 and result.stderr == "error: target row content mismatch: wide\n"
            sql(port, """UPDATE demo.wide SET d=-123456789012345678901.010000000001,
                payload=REPEAT(X'00ff',524288),t=X'f09f9880000d0a275c2c' WHERE i<0""")
        run("--resume").check_returncode()


def test(codec, suffix):
    print(codec)
    options = ["--compress", codec] if suffix else []
    dump_dir = work / "dump"
    chunks = [dump_dir / f"demo.{table}.{number:05}.native.sql{suffix}"
              for table, number in [("bag", 0), ("bag", 1), ("bag", 2), ("bag", 3),
                                    ("ids", 0), ("ids", 200000)]]
    entries = [f"{i}\t{chunk.name}\t{n}"
               for i, (chunk, n) in enumerate(zip(chunks, (2, 2, 2, 1, 1, 1)), 1)]
    with server(work / "source", "+09:00") as source:
        print(sql(source, "SELECT VERSION()"))
        sql(source, """CREATE DATABASE demo;
          CREATE TABLE demo.empty_table(v INT) ENGINE=InnoDB;
          CREATE TABLE demo.bag(v VARBINARY(8)) ENGINE=InnoDB;
          INSERT INTO demo.bag VALUES (0x61),(0x61),(NULL),(0x62),(0x61),(NULL),(0x62);
          CREATE TABLE demo.ids(id INT AUTO_INCREMENT PRIMARY KEY) ENGINE=InnoDB;
          INSERT INTO demo.ids VALUES (1),(999999)""")
        expected = sql(source, BAG)
        for dump, size in [("dump", "2"), ("other", "3")]:
            sp.run(["target/debug/mydumper-rs", work / dump, "--database", "demo",
                    "--port", str(source), "--rows-per-file", size, *options, "--threads", "3",
                    "--allow-global-read-lock", "--split-primary-key"], env=ENV, check=True)
    with server(work / "partial_target") as port:
        account(port)
        tail = chunks[-1]
        original = tail.read_bytes()
        tail.write_bytes(original[:-1])
        reject(command(port, "--resumable"), "SHA-256 mismatch")
        tail.write_bytes(original)
        if suffix:
            with reseal(tail, original[:-1]):
                reject(command(port, "--resumable"), "stream failed")
                assert not (work / "receipt").exists()
        disconnect(port, "ddl")
        reject(command(port, receipt="partial"), "database mismatch")
        reject(command(port, "--resumable"), "empty target")
    with server(work / "duplicates") as port:
        account(port)
        with reseal(chunks[-1], chunks[-2].read_bytes()):
            reject(command(port, "--resumable", receipt="duplicate"), "MySQL operation failed")
            reject(command(port, receipt="duplicate"), "MySQL operation failed")
            assert sql(port, LEDGER).splitlines() == entries[:-1]
            assert sql(port, "SELECT id FROM demo.ids") == "1"
    with server(work / "target", "-07:00") as port:
        account(port)
        for fault, count in [("mid", 1), ("before", 1), ("after", 2)]:
            disconnect(port, fault)
            if fault == "mid":
                partial_changes(port)
            ledger = sql(port, LEDGER)
            rows = sql(port, "SELECT COUNT(*) FROM demo.bag")
            print(fault, ledger, rows, sep="\n")
            assert ledger.splitlines() == entries[:count] and int(rows) == count * 2
        chunk = chunks[2]
        original = chunk.read_bytes()
        # Append an empty gzip member or skippable zstd frame. Decoded SQL
        # stays identical, so only a digest of stored bytes detects the edit.
        extra = {".gz": gzip.compress(b""), ".zst": bytes.fromhex("502a4d1800000000")}
        changed = original + extra[suffix] if suffix else chunks[0].read_bytes()
        truncation = "stream failed" if suffix else "invalid native framing"
        for error, replacement in [("input changed", changed), (truncation, original[:-1])]:
            assert original != replacement
            try:
                disconnect(port, error, lambda: chunk.write_bytes(replacement))
            finally:
                chunk.write_bytes(original)
            assert sql(port, LEDGER) == ledger
            assert sql(port, "SELECT COUNT(*) FROM demo.bag") == "4"
        with reseal(chunk, chunks[0].read_bytes()):
            reject(command(port), "mismatch")
        reject(command(port, "--resumable"), "empty target")
        reject(command(port, dump="other"), "mismatch")
        chunk = chunks[0]
        original = chunk.read_bytes()
        chunk.write_bytes(original + b"\n")
        reject(command(port), "SHA-256 mismatch")
        chunk.write_bytes(original)
        (work / "wrong").write_text("wrong")
        reject(command(port, receipt="wrong"), "mismatch")
        for _ in range(3):
            sp.run(command(port), env=ENV, check=True)
            assert sql(port, BAG) == expected
            assert sql(port, "SELECT id FROM demo.ids ORDER BY id") == "1\n999999"
            ledger = sql(port, LEDGER)
            assert ledger.splitlines() == entries
        swap = "UPDATE _myloader_rs_v1.chunks SET n=3-n WHERE seq IN (1,4)"
        sql(port, swap)
        unchanged_on_rejection(port, "swapped chunk counts", f"ledger row count mismatch: {chunks[0].name}")
        sql(port, swap)
        sql(port, "UPDATE _myloader_rs_v1.chunks SET digest=REPEAT(X'ff',64) WHERE seq=1")
        unchanged_on_rejection(port, "invalid ledger bytes", "invalid ledger row")
        digest = hashlib.sha256(chunks[0].read_bytes()).hexdigest()
        sql(port, f"UPDATE _myloader_rs_v1.chunks SET digest='{digest}' WHERE seq=1")
        completed_changes(port)
        print(ledger, expected, sep="\n")
    boundary_sample(options)
    # Give an otherwise identical offline copy a new server UUID.
    clone = work / "clone"
    shutil.copytree(work / "target", clone)
    (clone / "auto.cnf").unlink()
    with server(clone) as port:
        reject(command(port), "mismatch")
    with server(work / "target", "-07:00") as port:
        sql(port, "ALTER TABLE demo.bag ADD COLUMN unexpected INT")
        reject(command(port), "schema mismatch")
        sql(port, "ALTER TABLE demo.bag DROP COLUMN unexpected")
        sql(port, "UPDATE _myloader_rs_v1.chunks SET n=9 WHERE seq=6")
        reject(command(port), "row count mismatch")
        sql(port, "UPDATE _myloader_rs_v1.chunks SET n=1 WHERE seq=6")
        sql(port, "UPDATE _myloader_rs_v1.chunks SET digest=REPEAT('0',64) WHERE seq=6")
        reject(command(port), "invalid ledger prefix")
        assert sql(port, LEDGER) == ledger


MODE = "SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO';\n"
UTC = "SET SESSION time_zone='+00:00';\n"
EXPLICIT = "SET SESSION explicit_defaults_for_timestamp=1;\n"


def snapshot(port):
    return sql(port, UTC + """SHOW CREATE TABLE demo.a;
        SHOW CREATE TABLE demo.bag;
        SELECT * FROM demo.a;
        SELECT *, UNIX_TIMESTAMP(ts), UNIX_TIMESTAMP(u), MICROSECOND(dt), TIME_TO_SEC(span)
        FROM demo.bag ORDER BY d;
        START TRANSACTION;
        SET timestamp=1700000000;
        INSERT INTO demo.bag(d) VALUES ('2025-01-01');
        SELECT UNIX_TIMESTAMP(ts),UNIX_TIMESTAMP(u) FROM demo.bag WHERE d='2025-01-01';
        SET timestamp=1700000001;
        UPDATE demo.bag SET d='2025-01-02' WHERE d='2025-01-01';
        SELECT UNIX_TIMESTAMP(ts),UNIX_TIMESTAMP(u) FROM demo.bag WHERE d='2025-01-02';
        ROLLBACK""")


def precision_table(port):
    columns, values = [], []
    for p in range(7):
        fraction = "." + "123456"[:p] if p else ""
        for kind, base in [("TIME", "-123:45:01"), ("DATETIME", "1968-02-29 12:00:01"),
                           ("TIMESTAMP", "2020-01-01 01:02:03")]:
            columns.append(f"{kind}{p} {kind}({p}) NULL")
            values.append(f"'{base}{fraction}'")
    sql(port, "CREATE TABLE demo.z(" + ",".join(columns) + ") ENGINE=InnoDB;"
              "INSERT INTO demo.z VALUES (" + ",".join(values) + ")")


def temporal_changes(port):
    def mismatch(table, case):
        unchanged_on_rejection(port, case, f"target row content mismatch: {table}", TIME_STATE)

    sql(port, "UPDATE demo.a SET payload=2 WHERE n=1")
    mismatch("a", "same primary key with changed payload")
    sql(port, "UPDATE demo.a SET payload=1 WHERE n=1")

    # First two bag rows survived a lost COMMIT response. A new connection
    # sees different wall times for the same instant.
    views = sql(port, """SET time_zone='+09:00';
        SELECT ts, UNIX_TIMESTAMP(ts) FROM demo.bag WHERE ts IS NOT NULL;
        SET time_zone='-07:00';
        SELECT ts, UNIX_TIMESTAMP(ts) FROM demo.bag WHERE ts IS NOT NULL""").splitlines()
    assert views == ["2024-03-01 00:00:00.123456\t1709218800.123456",
                     "2024-02-29 08:00:00.123456\t1709218800.123456"], views
    print("same instant", views)
    for col in ["ts", "dt", "span", "u"]:
        keep = ",u=u" if col != "u" else ""
        for op in ["+", "-"]:
            sql(port, UTC + f"UPDATE demo.bag SET {col}={col}{op}INTERVAL 1 MICROSECOND"
                      f"{keep} WHERE d='2024-02-29'")
            if op == "+":
                mismatch("bag", f"{col} +1 microsecond")
    # Restore the date but leave the automatically updated timestamp changed.
    sql(port, UTC + """SET timestamp=1700000000;
        UPDATE demo.bag SET d='2024-02-28' WHERE d='2024-02-29';
        UPDATE demo.bag SET d='2024-02-29' WHERE d='2024-02-28'""")
    mismatch("bag", "automatic update")
    sql(port, "SET time_zone='+09:00'; UPDATE demo.bag SET u='2023-04-01 00:00:00.000001'"
              " WHERE d='2024-02-29'; SET GLOBAL time_zone='+05:30'")
    sp.run(command(port), env=ENV, check=True)
    sql(port, "UPDATE demo.z SET timestamp6=timestamp6+INTERVAL 1 MICROSECOND")
    mismatch("z", "completed timestamp +1 microsecond")
    sql(port, "UPDATE demo.z SET timestamp6=timestamp6-INTERVAL 1 MICROSECOND")
    print("temporal changes rejected before and after completion")


def temporal_files(port):
    # Build the native format independently of the exporter on this branch.
    def ddl(obj):
        return sql(port, MODE + UTC + "SHOW CREATE " + obj).split("\t", 1)[1].replace("\\n", "\n") + ";\n"

    files = {
        "demo-schema-create": ddl("DATABASE demo"),
        "demo.a-schema": ddl("TABLE demo.a"),
        "demo.bag-schema": UTC + EXPLICIT + ddl("TABLE demo.bag"),
        "demo.z-schema": UTC + EXPLICIT + ddl("TABLE demo.z"),
        "demo.a.00000": "INSERT INTO `a` (`n`,`payload`) VALUES (1,1);\n",
    }
    rows = sql(port, UTC + "SELECT QUOTE(d),QUOTE(dt),QUOTE(span),QUOTE(ts),QUOTE(u) FROM demo.bag")
    for idx, row in enumerate(rows.splitlines()):
        name = f"demo.bag.{idx // 2:05d}"
        files.setdefault(name, UTC)
        files[name] += "INSERT INTO `bag` (`d`,`dt`,`span`,`ts`,`u`) VALUES (" + row.replace("\t", ",") + ");\n"
    names = [f"{kind}{p}" for p in range(7) for kind in ("TIME", "DATETIME", "TIMESTAMP")]
    values = sql(port, UTC + "SELECT " + ",".join(f"QUOTE({n})" for n in names) + " FROM demo.z")
    files["demo.z.00000"] = (UTC + "INSERT INTO `z` (`" + "`,`".join(names)
                             + "`) VALUES (" + values.replace("\t", ",") + ");\n")
    return files


def encoded(body, suffix):
    data = (MODE + body).encode()
    if suffix == ".gz":
        return gzip.compress(data)
    if suffix == ".zst":
        # One small raw block in a single-segment zstd frame. No CLI needed
        # to reseal deliberately malformed SQL in the private Linux image.
        assert len(data) < 128 * 1024
        return (bytes.fromhex("28b52ffda0") + len(data).to_bytes(4, "little")
                + (len(data) * 8 + 1).to_bytes(3, "little") + data)
    return data


def seal(files, suffix):
    manifest = ["mydumper-rs v1 sha256"]
    for stem, body in files.items():
        path = work / "dump" / (stem + ".native.sql" + suffix)
        data = encoded(body, suffix)
        path.write_bytes(data)
        manifest.append(f"{hashlib.sha256(data).hexdigest()} {len(data)} {path.name}")
    manifest.append(f"complete {len(files)}")
    (work / "dump" / "mydumper-rs.manifest").write_text("\n".join(manifest) + "\n")


def temporal_test(codec, suffix):
    real = os.getenv("MYDUMPER_TEST_TEMPORAL_EXPORT") == "1"
    print("temporal", codec, "export" if real else "fixture", "+09:00 -> -07:00")
    (work / "dump").mkdir()
    with server(work / "source", "+09:00") as port:
        assert sql(port, "SELECT @@time_zone") == "+09:00"
        sql(port, """CREATE DATABASE demo;
            CREATE TABLE demo.a(n INT PRIMARY KEY, payload INT) ENGINE=InnoDB;
            INSERT INTO demo.a VALUES (1,1);
            CREATE TABLE demo.bag(d DATE,dt DATETIME(6),span TIME(6),
              ts TIMESTAMP(6) NULL DEFAULT '2019-05-06 08:00:00.000001',
              u TIMESTAMP(6) NULL DEFAULT CURRENT_TIMESTAMP(6) ON UPDATE CURRENT_TIMESTAMP(6)
            ) ENGINE=InnoDB;
            INSERT INTO demo.bag VALUES
              ('2024-02-29','1968-01-01 00:00:00.654321','-125:45:01.123456',
               '2024-03-01 00:00:00.123456','2023-04-01 00:00:00.000001'),
              (NULL,NULL,NULL,NULL,NULL),
              ('2023-01-01','1990-02-28 23:59:59.123456','36:00:00.000001',
               '2000-01-01 00:00:00.000009',NULL)""")
        precision_table(port)
        expected = snapshot(port)
        assert "1709218800.123456" in expected and "1700000001.000000" in expected
        files = temporal_files(port)
        if real:
            options = ["--compress", codec] if suffix else []
            sp.run(["target/debug/mydumper-rs", work / "export", "--database", "demo",
                    "--port", str(port), "--rows-per-file", "2", *options, "--threads", "3",
                    "--allow-global-read-lock"], env=ENV, check=True)
    with server(work / "target", "-07:00") as port:
        account(port)
        assert sql(port, "SELECT @@time_zone") == "-07:00"
        for name, old, new in [
                ("demo.bag-schema", EXPLICIT, ""),
                ("demo.bag-schema", UTC + EXPLICIT, ""),
                ("demo.bag-schema", "2019-05-05", "2019-02-29"),
                ("demo.bag.00001", UTC, ""),
                ("demo.bag.00001", UTC, UTC + UTC),
                ("demo.bag.00001", "+00:00", "-07:00"),
                ("demo.bag.00001", "2023-01-01", "2023-02-29"),
                ("demo.bag.00001", ".000009", ".0000099"),
                ("demo.bag.00001", "'2023-01-01'", "CURRENT_DATE"),
                ("demo.bag.00001", "'2023-01-01'", "'2023-01-01'); COMMIT; --"),
                ("demo.bag.00000", "-125:", "-839:"),
                ("demo.a.00000", "INSERT", UTC + "INSERT")]:
            assert old in files[name], (name, old)
            seal({**files, name: files[name].replace(old, new)}, suffix)
            reject(command(port, "--resumable"), "native preflight:")
            assert not (work / "receipt").exists()
            assert sql(port, "SELECT COUNT(*) FROM information_schema.schemata WHERE schema_name IN ('demo','_myloader_rs_v1')") == "0"
        if real:
            (work / "dump").rename(work / "invalid")
            (work / "export").rename(work / "dump")
        else:
            seal(files, suffix)
        entries = [f"{i}\tdemo.{stem}.native.sql{suffix}\t{count}"
                   for i, (stem, count) in enumerate([("a.00000", 1), ("bag.00000", 2),
                                                       ("bag.00001", 1), ("z.00000", 1)], 1)]
        chunk = work / "dump" / ("demo.bag.00000.native.sql" + suffix)
        original = chunk.read_bytes()
        if suffix:
            with reseal(chunk, original[:-1]):
                reject(command(port, "--resumable"), "stream failed")
                assert not (work / "receipt").exists()
        for fault, n in [("mid", 0), ("before", 0), ("after", 2)]:
            disconnect(port, fault)
            assert int(sql(port, "SELECT COUNT(*) FROM demo.bag")) == n
            assert sql(port, LEDGER).splitlines() == entries[:1 + n // 2]
            if fault == "mid":
                body = files["demo.bag.00000"]
                invalid = body.rsplit("\n", 2)[0] + "\nCOMMIT;\n"
                for error, changed in [("invalid UTC chunk header", body.replace(UTC, "")),
                                       ("invalid native row", invalid)]:
                    try:
                        disconnect(port, error, lambda: chunk.write_bytes(encoded(changed, suffix)))
                    finally:
                        chunk.write_bytes(original)
                    assert sql(port, LEDGER).splitlines() == entries[:1]
                    assert sql(port, "SELECT COUNT(*) FROM demo.bag") == "0"
            print("temporal", fault, n, sql(port, LEDGER))
        temporal_changes(port)
        for _ in range(3):
            sp.run(command(port), env=ENV, check=True)
            assert snapshot(port) == expected
            assert sql(port, LEDGER).splitlines() == entries
        print(expected)


if __name__ == "__main__":
    for mode, extension in [("plain", ""), ("gzip", ".gz"), ("zstd", ".zst")]:
        with tempfile.TemporaryDirectory(dir=Path("target").resolve()) as directory:
            work = Path(directory)
            test(mode, extension)
        with tempfile.TemporaryDirectory(dir=Path("target").resolve()) as directory:
            work = Path(directory)
            temporal_test(mode, extension)
