"""Two disposable, socket-only servers. No endpoint arguments accepted."""
import contextlib
import os
from pathlib import Path
import select
import socket
import subprocess as sp
import sys
import tempfile
import threading
import time


def sql(sock, query):
    return sp.check_output(["mysql", "--no-defaults", "-uroot",
                            "--protocol=socket", "-S", str(sock), "-NBe", query],
                           text=True).strip()


@contextlib.contextmanager
def server(root, name):
    work = root / name
    work.mkdir()
    sock = work / "mysql.sock"
    opts = ["--no-defaults", "--skip-networking", "--skip-log-bin", "--mysqlx=OFF",
            "--secure-file-priv=NULL", "--event-scheduler=OFF"]
    cid = None
    if len(sys.argv) == 2:
        # Parent directory is 0700. Only socket files cross the mount.
        cmd = ["docker", "run", "--rm", "--network", "none", "--cidfile", str(root / (name+".cid")),
               "-v", f"{work}:/socket", "--entrypoint", "bash", "mysql:"+sys.argv[1],
               "-ec", 'mysqld "$@" --initialize-insecure && exec mysqld "$@"', "init",
               *opts, "--user=root", "--datadir=/tmp/db", "--socket=/socket/mysql.sock",
               "--pid-file=/tmp/server.pid"]
        cid = root / (name+".cid")
    else:
        cmd = ["mysqld", *opts, f"--datadir={work}/db", f"--socket={sock}",
               f"--pid-file={work}/server.pid"]
        sp.run([*cmd, "--initialize-insecure"], check=True)
    proc = sp.Popen(cmd)
    try:
        for _ in range(900):
            assert proc.poll() is None
            if sock.exists():
                try:
                    print(name, sql(sock, "SELECT VERSION()"))
                    break
                except sp.CalledProcessError:
                    pass
            time.sleep(.1)
        else:
            raise TimeoutError(name)
        yield sock
    finally:
        if cid and cid.exists():
            sp.run(["docker", "stop", cid.read_text().strip()], check=True)
        else:
            proc.terminate()
        proc.wait(timeout=30)


def packet(conn):
    def read(n):
        data = b""
        while len(data) < n:
            part = conn.recv(n - len(data))
            if not part:
                raise EOFError
            data += part
        return data
    head = read(4)
    return head + read(int.from_bytes(head[:3], "little"))


def inject(listener, dst, fault, observed):
    with listener, socket.socket(socket.AF_UNIX) as server, listener.accept()[0] as client:
        server.connect(str(dst))
        while True:
            peer = select.select([client, server], [], [], 15)[0][0]
            try:
                msg = packet(peer)
            except EOFError:
                return
            if peer is client and fault == "alter" and msg[4:].startswith(b"\x03SELECT * FROM `damaged`"):
                sql(dst, "UPDATE shop.damaged SET label='altered' WHERE id=1")
                observed.append("changed")
            if peer is client and msg[4:].startswith(b"\x03RENAME TABLE "):
                if fault == "after":
                    server.sendall(msg)
                    assert packet(server)[4] == 0
                observed.append(msg[5:].decode())
                return
            (server if peer is client else client).sendall(msg)


def exercise(root, src, dst):
    dump = root/"dump"
    env = dict(os.environ, MYDUMPER_USER="root", MYDUMPER_PASSWORD="",
               MYLOADER_USER="root", MYLOADER_PASSWORD="")
    sql(src, """CREATE DATABASE shop; USE shop;
        CREATE TABLE a(id INT PRIMARY KEY AUTO_INCREMENT, label VARCHAR(50), amount DECIMAL(9,2), raw VARBINARY(20));
        INSERT INTO a VALUES(1,'shop.a',1.20,X'00FF'),(2,NULL,-2.00,X'');
        CREATE TABLE b(v INT, note VARCHAR(12)); INSERT INTO b VALUES(3,'new'),(3,'new');
        CREATE TABLE single_t(id INT PRIMARY KEY, v VARCHAR(20)); INSERT INTO single_t VALUES(5,'five');
        CREATE TABLE blank(id INT, v VARCHAR(10));
        CREATE TABLE untouched(id INT); INSERT INTO untouched VALUES(77)""")
    sp.run(["target/debug/mydumper-rs", dump, "--database", "shop", "--socket", src,
            "--rows-per-file", "1", "--compress", "gzip"], check=True, env=env)
    sql(dst, """CREATE DATABASE shop; USE shop;
        CREATE TABLE a(k INT PRIMARY KEY); INSERT INTO a VALUES(11);
        CREATE TABLE b(k INT); INSERT INTO b VALUES(12);
        CREATE TABLE single_t(k INT); INSERT INTO single_t VALUES(13);
        CREATE TABLE blank(k INT); INSERT INTO blank VALUES(16);
        CREATE TABLE untouched(id INT); INSERT INTO untouched VALUES(14);
        CREATE DATABASE neighbor; CREATE TABLE neighbor.a(id INT); INSERT INTO neighbor.a VALUES(15);
        CREATE USER limited@localhost; GRANT ALL ON shop.* TO limited@localhost""")
    uuid = sql(dst, "SELECT @@server_uuid")
    pair = "a:sa:oa,b:sb:ob"

    def run(names=pair, endpoint=dst, uid=uuid, user="root", account="root@localhost", ok=False):
        p = sp.run(["target/debug/myloader-rs", dump, "--execute", "--socket", endpoint,
                    "--confirm-target", uid, account, "shop", "--exclusive", "--replace-tables", names],
                   capture_output=True, text=True, env=dict(env, MYLOADER_USER=user))
        assert p.returncode == (0 if ok else 1), (p.stdout, p.stderr)
        assert sql(dst, "SELECT * FROM shop.untouched; SELECT * FROM neighbor.a") == "14\n15"
        print(p.stderr.strip())
        return p.stderr

    def originals():
        assert sql(dst, "USE shop; SELECT * FROM a; SELECT * FROM b") == "11\n12"

    assert "identity" in run(uid=sql(src, "SELECT @@server_uuid"))
    assert "identity" in run(account="wrong@localhost")
    assert "privileges" in run(user="limited", account="limited@localhost")
    unselected = next(dump.glob("shop.untouched.00000.*"))
    data = unselected.read_bytes()
    unselected.write_bytes(data + b"broken")
    run()
    unselected.write_bytes(data)
    run("a:sa:oa,b:sb:sa")
    run("a:sa:oa,b:sb:single_t")
    sql(dst, "GRANT SELECT(k) ON shop.a TO limited@localhost")
    assert "grants" in run()
    sql(dst, "REVOKE SELECT(k) ON shop.a FROM limited@localhost")
    sql(dst, "CREATE VIEW neighbor.dep AS SELECT * FROM shop.a")
    assert "views" in run()
    sql(dst, "DROP VIEW neighbor.dep; CREATE TRIGGER shop.tr BEFORE INSERT ON shop.a FOR EACH ROW SET NEW.k=1")
    assert "triggers" in run()
    sql(dst, "DROP TRIGGER shop.tr; CREATE TABLE neighbor.child(k INT, CONSTRAINT fk FOREIGN KEY(k) REFERENCES shop.a(k))")
    assert "foreign key" in run()
    sql(dst, "ALTER TABLE neighbor.child DROP FOREIGN KEY fk")
    assert sql(dst, "SHOW TABLES FROM shop") == "a\nb\nblank\nsingle_t\nuntouched"
    originals()
    run("single_t:ss:osaved", ok=True)
    assert sql(dst, "USE shop; SELECT * FROM single_t; SELECT * FROM osaved") == "5\tfive\n13"
    run("single_t:ss:osaved")
    assert "occupied" in run("a:sa:oa,b:sb:osaved")
    assert sql(dst, "SHOW TABLES FROM shop LIKE 'sa'") == ""
    assert sql(dst, "SELECT * FROM shop.osaved") == "13"
    originals()
    for fault in ("alter", "before", "after"):
        proxy = root/fault
        listener = socket.socket(socket.AF_UNIX)
        listener.bind(str(proxy))
        listener.listen()
        observed = []
        thread = threading.Thread(target=inject, args=(listener, dst, fault, observed), daemon=True)
        thread.start()
        names = {"alter": "a:damaged:orig", "before": "a:xa:ya,b:xb:yb", "after": pair}[fault]
        err = run(names, endpoint=proxy)
        thread.join(5)
        if fault == "alter":
            assert "verification failed" in err and observed == ["changed"], err
            originals()
            assert sql(dst, "SELECT label FROM shop.damaged WHERE id=1") == "altered"
            continue
        assert "outcome unknown" in err and len(observed) == 1, err
        print(observed)
        assert observed[0].count(" TO ") == 4
        if fault == "before":
            originals()
            assert sql(dst, "SHOW TABLES FROM shop LIKE 'y%'") == ""
            assert sql(dst, "SELECT COUNT(*) FROM shop.xa; SELECT COUNT(*) FROM shop.xb") == "2\n2"
    assert sql(dst, "USE shop; SELECT * FROM oa; SELECT * FROM ob") == "11\n12"
    query = "USE shop; SHOW CREATE TABLE a; SHOW CREATE TABLE b; SELECT id,label,amount,HEX(raw) FROM a ORDER BY id; SELECT * FROM b"
    assert sql(src, query) == sql(dst, query)
    assert sql(dst, "SHOW TABLES FROM shop LIKE 's_'") == ""
    run("blank:bs:bo,untouched_copy:us:uo")
    run("blank:bs:bo,b:bn:backup_b", ok=True)
    assert sql(dst, "SELECT COUNT(*) FROM shop.blank; SELECT * FROM shop.bo") == "0\n16"
    assert sql(dst, "SELECT * FROM shop.backup_b") == "3\tnew\n3\tnew"
    print("Verified single and atomic multi-table replacement, dependencies, identity, grants and lost responses")


with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
    base = Path(tmp)
    os.environ["MYSQL_TEST_LOGIN_FILE"] = str(base / "unused")
    os.environ.pop("MYSQL_PWD", None)
    with server(base, "source") as source, server(base, "dest") as dest:
        exercise(base, source, dest)
