"""Exercise registration on disposable servers only. See docs/query-guard.md."""
from contextlib import contextmanager
import os
from pathlib import Path
import secrets
import select
import subprocess as sp
import sys
import tempfile
import time

import query_guard


def exercise(work, port, password):
    client = ["mysql", "--no-defaults", "--login-path=guard", "--protocol=TCP",
              "-h127.0.0.1", f"-P{port}", "--skip-reconnect", "--comments", "-BN"]
    base = ["--long-query-guard", "1", "--long-query-wait", "3", "--kill-long-queries"]

    def sql(statement):
        return sp.check_output(client, input=statement.encode(), timeout=5).decode().strip()

    def dump(name, ticket, success=False, user="root", position="local", flags=base):
        path = work / name
        result = sp.run([query_guard.BIN / "mydumper-rs", path, "--database", "sample",
                         "--port", str(port), "--rows-per-file", "8", "--compress", "gzip",
                         "--threads", "2", "--allow-global-read-lock", "--split-primary-key",
                         "--snapshot-position", position, *flags, ticket],
                        env=dict(os.environ, MYDUMPER_USER=user, MYDUMPER_PASSWORD=password),
                        capture_output=True, timeout=12)
        output = (result.stdout + result.stderr).decode()
        for private in (password, ticket.split(":")[4], "SLEEP", "restricted", "SELECT"):
            assert private not in output
        assert result.returncode == (0 if success else 1), (name, output)
        if not success:
            assert list(path.iterdir()) == [path / "dump.partial"], name
        else:
            assert b"SOURCE_LOG_POS" in (path / "metadata").read_bytes()

    def wait_for(statement):
        for _ in range(100):
            value = sql(statement)
            if value:
                return value
            time.sleep(.05)
        raise TimeoutError("expected event unavailable")

    @contextmanager
    def reader(db="sample", setup="SET SESSION transaction_read_only=ON", registered=True):
        nonce = secrets.token_hex(16)
        with sp.Popen([*client, "--force", "--unbuffered", db], stdin=sp.PIPE,
                      stdout=sp.PIPE, stderr=sp.PIPE, text=True) as proc:
            try:
                lock = f"GET_LOCK('md:{nonce}',0)" if registered else "1"
                proc.stdin.write(f"{setup}; SELECT {lock},CONNECTION_ID();\n")
                proc.stdin.flush()
                acquired, cid = proc.stdout.readline().strip().split()
                assert acquired == "1"
                proc.stdin.write(f"SELECT /*md:{nonce}*/ COUNT(*) FROM `t` WHERE SLEEP(1)=0;\n")
                proc.stdin.flush()
                identity = wait_for(f"""SELECT CONCAT_WS(':',@@server_uuid,p.ID,t.THREAD_ID,s.EVENT_ID)
                    FROM information_schema.processlist p
                    JOIN performance_schema.threads t ON t.PROCESSLIST_ID=p.ID
                    JOIN performance_schema.events_statements_current s USING(THREAD_ID)
                    WHERE p.ID={cid} AND p.TIME>=1 AND p.STATE='User sleep'""")
                ticket = f"{identity}:{nonce}:paced:t"
                yield proc, cid, ticket
            finally:
                proc.stdin.close()

    sql(f"""CREATE DATABASE sample;
        CREATE TABLE sample.t(id INT PRIMARY KEY) ENGINE=InnoDB;
        INSERT INTO sample.t VALUES {','.join(f'({i})' for i in range(15))};
        CREATE DATABASE other_db;
        CREATE TABLE other_db.t LIKE sample.t;
        INSERT INTO other_db.t VALUES (1),(2),(3);
        CREATE USER 'restricted'@'%' IDENTIFIED BY '{password}';
        GRANT SELECT, TRIGGER, EVENT, RELOAD ON *.* TO 'restricted'@'%';""")

    def interrupted(proc, cid):
        assert select.select([proc.stderr], [], [], 3)[0]
        assert "1317" in proc.stderr.readline()
        assert sql(f"SELECT COMMAND FROM information_schema.processlist WHERE ID={cid}") == "Sleep"
        assert proc.poll() is None

    # A short table lets refused statements finish naturally.
    sql("DELETE FROM sample.t WHERE id>=4")
    for name, options in [
        ("natural", {}),
        ("writable", {"setup": "SET SESSION transaction_read_only=OFF"}),
        ("transaction", {"setup": "SET SESSION transaction_read_only=ON; START TRANSACTION READ ONLY"}),
        ("unregistered", {"registered": False}),
        ("other", {"db": "other_db"}),
    ]:
        with reader(**options) as (proc, cid, ticket):
            if name != "natural":
                dump(name, ticket)
            assert proc.stdout.readline().strip() == ("3" if name == "other" else "4")
            dump(name + "-completed", ticket)
            # Deliberately violate the no-reuse contract to check stale tickets.
            if name == "natural":
                proc.stdin.write("SELECT SLEEP(3), 42;\n")
                proc.stdin.flush()
                wait_for(f"SELECT ID FROM information_schema.processlist WHERE ID={cid} AND TIME>=1 AND STATE='User sleep'")
                dump("reused", ticket)
                assert proc.stdout.readline().strip() == "0\t42"

    sql("INSERT INTO sample.t VALUES " + ",".join(f"({i})" for i in range(4, 30)))
    with reader() as (proc, cid, ticket):
        for i, replacement in enumerate(["00000000-0000-0000-0000-000000000000",
                                         "4000000000", "4000000000", "4000000000",
                                         secrets.token_hex(16), "count", "u"]):
            parts = ticket.split(":")
            parts[i] = replacement
            dump(f"wrong-{i}", ":".join(parts))
        dump("young", ticket, flags=[base[0], "300", *base[2:]])
        dump("no-process", ticket, user="restricted")
        sql("GRANT PROCESS ON *.* TO 'restricted'@'%'")
        dump("no-kill", ticket, user="restricted")
        sql("UPDATE performance_schema.setup_consumers SET ENABLED='NO' WHERE NAME='events_transactions_current'")
        dump("blind", ticket)
        sql("UPDATE performance_schema.setup_consumers SET ENABLED='YES' WHERE NAME='events_transactions_current'")
        with reader(db="other_db") as (other, _, _):
            dump("ambiguous", ticket)
            sql("INSERT INTO sample.t VALUES (42)")
            assert other.stdout.readline().strip() == "3"
        # Same account, ordinary unregistered write in flight. Both must survive.
        with sp.Popen([*client, "-e", "UPDATE sample.t SET id=99 WHERE id=0 AND SLEEP(4)=0"],
                      stdout=sp.PIPE) as writer:
            wait_for("SELECT ID FROM information_schema.processlist "
                     "WHERE STATE='User sleep' AND TIME>=1 AND INFO LIKE 'UPDATE sample.t%'")
            dump("active-write", ticket)
            assert writer.wait(timeout=6) == 0
            assert sql("SELECT COUNT(*) FROM sample.t WHERE id=99") == "1"
        dump("success", ticket, True)
        interrupted(proc, cid)
        dump("replay", ticket)
    # A later snapshot failure cannot undo the cancellation.
    with reader() as (proc, cid, ticket):
        dump("partial", ticket, position="replica")
        interrupted(proc, cid)
    expected = sql("SELECT * FROM sample.t ORDER BY id")
    sql("DROP DATABASE sample; DROP DATABASE other_db")
    sp.run([query_guard.BIN / "myloader-rs", work / "success", "--execute", "--port",
            str(port), "--login-path", "guard"], check=True)
    assert expected == sql("SELECT * FROM sample.t ORDER BY id")
    print("Registered read and restore passed")


def docker(work, version):
    password = query_guard.credentials(work)
    secret = work / "password"
    secret.write_text(password)
    secret.chmod(0o444)  # container uid, inside a private 0700 directory
    server = sp.check_output([
        "docker", "run", "--rm", "-d", "-p", "127.0.0.1::3306",
        "-v", f"{secret}:/run/mysql-password:ro", "-e", "MYSQL_ROOT_HOST=%",
        "-e", "MYSQL_ROOT_PASSWORD_FILE=/run/mysql-password", f"mysql:{version}",
    ], text=True).strip()
    try:
        endpoint = sp.check_output(["docker", "port", server, "3306/tcp"], text=True)
        host, raw_port = endpoint.strip().split(":")
        assert host == "127.0.0.1"
        port = int(raw_port)
        for _ in range(90):
            result = sp.run(["mysql", "--no-defaults", "--login-path=guard", "--protocol=TCP",
                             "-h127.0.0.1", f"-P{port}", "-BN", "-e", "SELECT VERSION()"],
                            capture_output=True, text=True, timeout=5)
            if result.returncode == 0:
                assert result.stdout.startswith(version + ".")
                print("MySQL", result.stdout.strip())
                exercise(work, port, password)
                return
            time.sleep(1)
        raise TimeoutError("container startup")
    finally:
        sp.run(["docker", "rm", "-f", server], check=True)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        if len(sys.argv) == 1:
            query_guard.main(Path(directory), exercise)
        elif sys.argv[1:] in (["--docker", "8.0"], ["--docker", "8.4"]):
            docker(Path(directory), sys.argv[2])
        else:
            raise SystemExit("expected [--docker 8.0|8.4]")
