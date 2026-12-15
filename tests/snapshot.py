"""Run after cargo build --locked with MySQL 8 binaries on PATH."""
import os
from pathlib import Path
import secrets
import shutil
import signal
import socket
import subprocess as sp
import sys
import tempfile
import time
from contextlib import contextmanager


BIN = Path("target/release" if sys.argv[1:] == ["--release"] else "target/debug")


def sql(port, statement, error=None):
    result = sp.run(["mysql", "--no-defaults", "--login-path=snapshot", "--protocol=TCP",
                     "-h127.0.0.1", f"-P{port}", "-BN", "-e", statement],
                    capture_output=True, text=True, timeout=10)
    if error:
        assert result.returncode and error in result.stderr, result.stderr
    elif result.returncode:
        raise RuntimeError(result.stderr)
    return result.stdout.strip()


@contextmanager
def server(data, password):
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    base = Path(shutil.which("mysqld")).resolve().parents[1]
    cmd = [shutil.which("mysqld"), "--no-defaults",
           f"--basedir={base if sys.platform == 'darwin' else '/usr'}",
           f"--datadir={data}", "--secure-file-priv=NULL"]
    sp.run(cmd + ["--initialize-insecure"], check=True)
    init = data / "init.sql"
    init.write_text(f"ALTER USER 'root'@'localhost' IDENTIFIED BY '{password}';\n")
    proc = sp.Popen(cmd + [f"--init-file={init}", "--bind-address=127.0.0.1", f"--port={port}", "--mysqlx=OFF",
                           "--skip-log-bin", f"--socket={data}/test.sock"])
    try:
        for _ in range(200):
            assert proc.poll() is None
            try:
                if Path(sql(port, "SELECT @@datadir")).samefile(data):
                    print("Private MySQL", sql(port, "SELECT VERSION()"))
                    break
            except RuntimeError:
                time.sleep(.1)
        else:
            raise RuntimeError("server startup failed")
        init.unlink()
        yield port
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=30)
        except sp.TimeoutExpired:
            proc.kill()
            proc.wait()


def exercise(src, dst, work):
    password = secrets.token_hex(16)
    sql(src, """CREATE DATABASE shop;
        CREATE DATABASE probe;
        CREATE TABLE probe.t(id INT);
        CREATE TABLE shop.a(id INT PRIMARY KEY, v INT, d DATE);
        INSERT INTO shop.a WITH RECURSIVE seq(n) AS
          (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<1000)
          SELECT n, 1, '2024-02-29' FROM seq;
        CREATE TABLE shop.b LIKE shop.a;
        INSERT INTO shop.b SELECT * FROM shop.a;""")
    for user in ("limited", "protected"):
        sql(src, f"CREATE USER '{user}'@'%' IDENTIFIED BY '{password}'")
    sql(src, """GRANT SELECT,TRIGGER,EVENT ON shop.* TO protected;
                GRANT SHOW_ROUTINE,BACKUP_ADMIN ON *.* TO protected""")

    def dump(name, mode, user="limited"):
        return sp.Popen([BIN / "mydumper-rs", work / name, "--database", "shop",
                         "--port", str(src), "--rows-per-file", "25", *mode.split()],
                        env=dict(os.environ, MYDUMPER_USER=user, MYDUMPER_PASSWORD=password),
                        stderr=sp.PIPE, text=True)

    def fail(name, expected, mode="--no-locks", user="limited"):
        proc = dump(name, mode, user)
        err = proc.communicate(timeout=10)[1]
        assert proc.returncode and expected in err and password not in err, err
        assert (work / name / "dump.partial").exists()
        assert not (work / name / "mydumper-rs.manifest").exists()
        print(name, err.strip())

    sql(src, "GRANT SELECT ON shop.a TO limited")
    fail("partial", "SELECT")
    sql(src, "GRANT SELECT ON shop.* TO limited")
    fail("trigger", "TRIGGER")
    sql(src, "GRANT TRIGGER ON shop.* TO limited")
    fail("event", "EVENT")
    sql(src, "GRANT EVENT ON shop.* TO limited")
    fail("routine", "SHOW_ROUTINE")
    sql(src, "GRANT SHOW_ROUTINE ON *.* TO limited")
    fail("denied", "BACKUP_ADMIN", "--backup-lock")
    fail("default", "direct global", "")
    fail("parallel", "direct global", "--threads 2 --allow-global-read-lock", "protected")
    sql(src, "CREATE PROCEDURE shop.p() SELECT 1")
    fail("object", "unsupported trigger", "--backup-lock", "protected")
    sql(src, "SET lock_wait_timeout=2; DROP PROCEDURE shop.p; ALTER TABLE probe.t ADD x INT")
    # A conflicting metadata lock must not leave the export waiting indefinitely.
    blocker = sp.Popen(["mysql", "--no-defaults", "--login-path=snapshot", "--protocol=TCP",
                        "-h127.0.0.1", f"-P{src}", "-BN", "--unbuffered"],
                       stdin=sp.PIPE, stdout=sp.PIPE, text=True)
    try:
        blocker.stdin.write("LOCK TABLES shop.a WRITE; SELECT 1;\n")
        blocker.stdin.flush()
        assert blocker.stdout.readline().strip() == "1"
        start = time.monotonic()
        fail("timeout", "failed", "--backup-lock", "protected")
        elapsed = time.monotonic() - start
        assert 2 <= elapsed < 9, elapsed
        print("metadata conflict aborted after", elapsed)
    finally:
        blocker.stdin.close()
        blocker.wait(timeout=10)
    sql(src, "SET lock_wait_timeout=2; ALTER TABLE probe.t ADD y INT")

    for i, (user, mode) in enumerate([("limited", "--no-locks"),
                                      ("protected", "--compress gzip --backup-lock")], 1):
        out = work / user
        proc = dump(user, mode, user)
        try:
            deadline = time.monotonic() + 10
            while not list(out.glob("shop.a.00000.*")):
                assert proc.poll() is None and time.monotonic() < deadline
                time.sleep(.001)
            # Pause between tables so the two-table commit must straddle their reads.
            proc.send_signal(signal.SIGSTOP)
            assert os.WIFSTOPPED(os.waitpid(proc.pid, os.WUNTRACED)[1])
            assert not list(out.glob("shop.b*"))
            sql(src, """START TRANSACTION; UPDATE shop.a SET v=v+1;
                        UPDATE shop.b SET v=v+1; COMMIT""")
            sql(src, f"SET lock_wait_timeout=1; ALTER TABLE probe.t ADD c{i} INT",
                "1205" if i == 2 else None)
            proc.send_signal(signal.SIGCONT)
            err = proc.communicate(timeout=30)[1]
            assert proc.returncode == 0, err
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
        sql(src, f"SET lock_wait_timeout=2; ALTER TABLE probe.t ADD done{i} INT")
        sp.run([BIN / "myloader-rs", out, "--execute", "--port", str(dst),
                "--login-path", "snapshot"], check=True, timeout=90)
        for table in ("a", "b"):
            assert sql(src, f"SELECT COUNT(*) FROM shop.{table} WHERE v={i+1}") == "1000"
            result = sql(dst, f"""SELECT COUNT(*), MIN(v), MAX(v), SUM(d='2024-02-29')
                                  FROM shop.{table}""")
            assert result == f"1000\t{i}\t{i}\t1000", result
        print(mode, "restored 2 x 1000 rows at version", i)
        sql(dst, "DROP DATABASE shop")


with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
    root = Path(tmp).resolve()
    os.environ.update(HOME=tmp, MYSQL_TEST_LOGIN_FILE=str(root / ".mylogin.cnf"))
    os.environ.pop("MYSQL_PWD", None)
    secret = secrets.token_hex(24)
    sp.run(["mysql_config_editor", "set", "--login-path=snapshot", "--user=root", "--password"],
           input=secret + "\n", text=True, start_new_session=True, check=True)
    with server(root / "src", secret) as source, server(root / "dst", secret) as destination:
        exercise(source, destination, root)
