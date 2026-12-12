"""Run after cargo build --locked. Only launches private, disposable MySQL 8 servers."""
import contextlib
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
def server(data):
    with listener() as sock:
        port = sock.getsockname()[1]
    args = ["mysqld", "--no-defaults", f"--datadir={data}", "--mysqlx=OFF",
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


def disconnect(port, fault):
    # No driver hooks. Relay unencrypted small MySQL packets, then withhold
    # the request or its actual OK response on this connection only.
    with listener() as proxy:
        args = command(proxy.getsockname()[1],
                       "--resumable" if fault in ("mid", "ddl") else "--resume",
                       receipt="partial" if fault == "ddl" else "receipt")
        with sp.Popen(args, env=ENV, stderr=sp.PIPE, text=True) as loader:
            client, _ = proxy.accept()
            with client, socket.create_connection((HOST, port)) as upstream:
                commits = 0
                while True:
                    ready, _, _ = select.select([client, upstream], [], [], 10)
                    assert ready, "relay timeout"
                    if upstream in ready:
                        client.sendall(packet(upstream))
                        continue
                    msg = packet(client)
                    if fault == "ddl" and b"CREATE TABLE `bag`" in msg:
                        break
                    if fault == "mid" and commits == 1 and b"INSERT INTO `bag`" in msg:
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


def test():
    with server(work / "source") as source:
        sql(source, """CREATE DATABASE demo;
          CREATE TABLE demo.bag(v VARBINARY(8)) ENGINE=InnoDB;
          INSERT INTO demo.bag VALUES (0x61),(0x61),(NULL),(0x62),(0x61),(NULL),(0x62);
          CREATE TABLE demo.ids(id INT AUTO_INCREMENT PRIMARY KEY) ENGINE=InnoDB;
          INSERT INTO demo.ids VALUES (1),(999999)""")
        expected = sql(source, BAG)
        for dump, size in [("dump", "2"), ("other", "3")]:
            sp.run(["target/debug/mydumper-rs", work / dump, "--database", "demo",
                    "--port", str(source), "--rows-per-file", size, "--threads", "3",
                    "--allow-global-read-lock", "--split-primary-key"], env=ENV, check=True)
    with server(work / "partial_target") as port:
        account(port)
        disconnect(port, "ddl")
        reject(command(port, receipt="partial"), "database mismatch")
        reject(command(port, "--resumable"), "empty target")
    with server(work / "target") as port:
        account(port)
        for fault, count in [("mid", 1), ("before", 1), ("after", 2)]:
            disconnect(port, fault)
            ledger = sql(port, LEDGER)
            rows = sql(port, "SELECT COUNT(*) FROM demo.bag")
            print(fault, ledger, rows, sep="\n")
            assert len(ledger.splitlines()) == count and int(rows) == count * 2
        reject(command(port, "--resumable"), "empty target")
        reject(command(port, dump="other"), "mismatch")
        chunk = next((work / "dump").glob("demo.bag.00000.*"))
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
            assert len(ledger.splitlines()) == 6 and "ids.200000." in ledger
        print(ledger, expected, sep="\n")
    # Give an otherwise identical offline copy a new server UUID.
    clone = work / "clone"
    shutil.copytree(work / "target", clone)
    (clone / "auto.cnf").unlink()
    with server(clone) as port:
        reject(command(port), "mismatch")
    with server(work / "target") as port:
        sql(port, "ALTER TABLE demo.bag ADD COLUMN unexpected INT")
        reject(command(port), "schema mismatch")
        sql(port, "ALTER TABLE demo.bag DROP COLUMN unexpected")
        sql(port, "UPDATE _myloader_rs_v1.chunks SET n=9 WHERE seq=6")
        reject(command(port), "row count mismatch")
        sql(port, "UPDATE _myloader_rs_v1.chunks SET n=1 WHERE seq=6")
        sql(port, "UPDATE _myloader_rs_v1.chunks SET digest=REPEAT('0',64) WHERE seq=6")
        reject(command(port), "invalid ledger prefix")
        assert sql(port, LEDGER) == ledger


with tempfile.TemporaryDirectory(dir=Path("target").resolve()) as directory:
    work = Path(directory)
    test()
