"""Run after cargo build --locked with MySQL 8 server and clients on PATH."""
import os
from pathlib import Path
import secrets
import shutil
import socket
import subprocess as sp
import sys
import tempfile
import time

BIN = Path("target/debug").resolve()
POSITION = ["--snapshot-position", "local"] if sys.argv[1:] == ["--position"] else []


def exercise(work, port, password):
    client = ["mysql", "--no-defaults", "--login-path=guard", "--protocol=TCP",
              "-h127.0.0.1", f"-P{port}", "--skip-reconnect", "-BN"]

    def sql(statement, timeout=4):
        return sp.check_output(client, input=statement.encode(), timeout=timeout)

    def dump(name, *options, user="root"):
        return sp.Popen([BIN / "mydumper-rs", work / name, "--database", "sample",
                         "--port", str(port), "--rows-per-file", "1", "--threads", "2",
                         "--allow-global-read-lock", "--split-primary-key", *POSITION, *options],
                        env=dict(os.environ, MYDUMPER_USER=user, MYDUMPER_PASSWORD=password),
                        stdout=sp.PIPE, stderr=sp.STDOUT)

    def failed(name, proc, reason):
        output = proc.communicate(timeout=10)[0]
        assert proc.returncode == 1 and reason in output, name
        for private in (b"secret_marker", b"restricted", password.encode(), b"SLEEP"):
            assert private not in output
        path = work / name
        assert list(path.iterdir()) == [path / "dump.partial"]
        result = sp.run([BIN / "myloader-rs", path, "--dry-run"], capture_output=True)
        assert result.returncode and b"dump.partial" in result.stderr

    sql(f"""CREATE DATABASE sample;
        CREATE TABLE sample.t(id INT PRIMARY KEY, v INT) ENGINE=InnoDB;
        INSERT INTO sample.t VALUES (1,10);
        CREATE DATABASE other_db;
        CREATE TABLE other_db.t(id INT PRIMARY KEY) ENGINE=InnoDB;
        INSERT INTO other_db.t VALUES (1);
        CREATE USER 'restricted'@'%' IDENTIFIED BY '{password}';
        GRANT SELECT, TRIGGER, EVENT, RELOAD ON *.* TO 'restricted'@'%';""")
    guard = ["--long-query-guard", "1"]
    for index, flags in enumerate([guard, ["--threads", "2", *guard], ["--long-query-wait", "1"]]):
        path = work / f"invalid{index}"
        result = sp.run([BIN / "mydumper-rs", path, "--database", "sample", "--port",
                         str(port), "--rows-per-file", "1", *flags], capture_output=True)
        assert result.returncode and not path.exists()
    failed("denied", dump("denied", *guard, user="restricted"), b"PROCESS")
    with sp.Popen(client + ["-e", "SELECT SLEEP(12) AS secret_marker FROM other_db.t; SELECT 42"],
                  stdout=sp.PIPE) as reader:
        for _ in range(80):
            if sql("""SELECT COUNT(*) FROM information_schema.processlist
                      WHERE STATE='User sleep' AND TIME>=1""") == b"1\n":
                break
            time.sleep(.05)
        else:
            raise RuntimeError("long read did not start")
        failed("busy", dump("busy", *guard), b"active statements")
        start = time.monotonic()
        pending = dump("waiting", *guard, "--long-query-wait", "2")
        time.sleep(.4)
        sql("INSERT INTO sample.t VALUES (2,20)", timeout=1)
        assert pending.poll() is None
        failed("waiting", pending, b"wait expired")
        assert 1.9 < time.monotonic() - start < 4
        # Below threshold at sampling time. FTWRL must still time out.
        start = time.monotonic()
        failed("race", dump("race", "--long-query-guard", "60"), b"error:")
        assert 2 < time.monotonic() - start < 8
        sql("INSERT INTO sample.t VALUES (3,30)", timeout=1)
        assert reader.poll() is None
        # An idle session older than the threshold must not delay success.
        with sp.Popen(client, stdin=sp.PIPE) as idle:
            success = dump("success", *guard, "--long-query-wait", "15")
            time.sleep(.4)
            assert success.poll() is None and idle.poll() is None
            assert reader.communicate(timeout=12)[0] == b"0\n42\n"
            assert success.communicate(timeout=5) == (b"t: 3 rows\n", None)
            assert success.returncode == 0
            idle.stdin.close()
    path = work / "success"
    assert (path / "mydumper-rs.manifest").is_file() and not (path / "dump.partial").exists()
    if POSITION:
        assert b"SOURCE_LOG_POS" in (path / "metadata").read_bytes()
    check = "SHOW CREATE TABLE sample.t; SELECT * FROM sample.t ORDER BY id"
    expected = sql(check)
    sql("DROP DATABASE sample; DROP DATABASE other_db")
    sp.run([BIN / "myloader-rs", path, "--execute", "--port", str(port),
            "--login-path", "guard"], check=True)
    assert sql(check) == expected
    print("Query guard and restore passed")


def credentials(work):
    os.environ.update(HOME=str(work), MYSQL_TEST_LOGIN_FILE=str(work / ".mylogin.cnf"))
    os.environ.pop("MYSQL_PWD", None)
    password = secrets.token_hex(24)
    sp.run(["mysql_config_editor", "set", "--login-path=guard", "--user=root", "--password"],
           input=password + "\n", text=True, start_new_session=True, check=True)
    return password


def main(work, run=exercise):
    password = credentials(work)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    data = work / "data"
    data.mkdir()
    args = [shutil.which("mysqld"), "--no-defaults", f"--datadir={data}", "--mysqlx=OFF",
            "--secure-file-priv=NULL", "--bind-address=127.0.0.1", f"--port={port}",
            "--socket=guard.sock", "--pid-file=guard.pid", "--log-error=server.log"]
    if sys.platform.startswith("linux"):
        args.append("--basedir=/usr")
    sp.run([*args, "--initialize-insecure"], cwd=data, check=True)
    init = work / "init.sql"
    init.write_text(f"ALTER USER 'root'@'localhost' IDENTIFIED BY '{password}';\n")
    server = sp.Popen([*args, f"--init-file={init}"], cwd=data)
    try:
        for _ in range(900):
            assert server.poll() is None
            if (data / "guard.pid").exists() and (data / "guard.sock").exists():
                info = sp.check_output(["mysql", "--no-defaults", "--login-path=guard",
                                        "--protocol=TCP", "-h127.0.0.1", f"-P{port}",
                                        "-BN", "-e", "SELECT @@datadir, VERSION()"])
                directory, version = info.decode().strip().split("\t")
                assert data.samefile(directory) and version.startswith("8.")
                print("MySQL", version, flush=True)
                run(work, port, password)
                return
            time.sleep(.1)
        raise TimeoutError("server startup")
    finally:
        server.terminate()
        try:
            server.wait(timeout=30)
        except sp.TimeoutExpired:
            server.kill()
            server.wait()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        main(Path(directory))
