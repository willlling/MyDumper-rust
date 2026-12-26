"""Private socket-only MySQL instances. Pass 8.0 or 8.4 for Docker on Linux,
or an absolute MySQL bin directory for local testing."""
import contextlib
import hashlib
import json
import os
from pathlib import Path
import secrets
import subprocess as sp
import sys
import tempfile
import time


binary = sys.argv[1]
docker = binary in ("8.0", "8.4")
if not docker:
    assert Path(binary).is_absolute()
    os.environ["PATH"] = binary + ":" + os.environ["PATH"]
dump = Path("target/debug/mydumper-rs")
load = Path("target/debug/myloader-rs")
password = secrets.token_hex(16)
flag = "--triggers"


def sql(sock, query):
    result = sp.run(["mysql", "--no-defaults", "-uroot", "-S", sock, "-BNr"],
                    input=query, capture_output=True, text=True, timeout=15)
    assert result.returncode == 0, result.stderr.replace(password, "***")
    return result.stdout.strip()


@contextlib.contextmanager
def server(name, options):
    root = work / name
    root.mkdir()
    sock = root / "mysql.sock"
    args = ["mysqld", "--no-defaults", f"--datadir={root}/data",
            "--secure-file-priv=NULL", "--skip-networking", "--mysqlx=OFF",
            f"--socket={sock}", f"--pid-file={root}/pid", "--skip-log-bin", *options]
    if docker:
        container = "trg-" + secrets.token_hex(8)
        cmd = ["docker", "run", "--name", container, "--network=none",
               "--user", f"{os.getuid()}:{os.getgid()}", "-v", f"{root}:{root}",
               "--entrypoint", "bash", "mysql:" + binary, "-c",
               '"$@" --initialize-insecure && exec "$@"', "sh", *args]
    else:
        args.append(f"--basedir={Path(binary).parent}")
        sp.run([*args, "--initialize-insecure"], check=True, timeout=90)
        cmd = args
    p = sp.Popen(cmd)
    try:
        for _ in range(240):
            if p.poll() is not None:
                raise RuntimeError("private mysqld failed")
            if sock.exists():
                try:
                    version = sql(sock, "SELECT VERSION()")
                    break
                except AssertionError:
                    pass
            time.sleep(.5)
        else:
            raise RuntimeError("startup timed out")
        assert version.startswith((binary + ".",) if docker else ("8.0.", "8.4."))
        print("private", name, version)
        sql(sock, f"""
            CREATE USER owner@localhost IDENTIFIED BY '{password}';
            GRANT CREATE, INSERT, UPDATE, SELECT, TRIGGER, EVENT ON *.* TO owner@localhost;
            CREATE USER limited@localhost IDENTIFIED BY '{password}';
            GRANT CREATE, INSERT, UPDATE, SELECT, EVENT ON *.* TO limited@localhost;
        """)
        yield sock
    finally:
        if docker:
            sp.run(["docker", "rm", "-f", "-v", container], check=True)
        elif p.poll() is None:
            p.terminate()
        p.wait(timeout=30)


def auth(sock, user="owner"):
    path = work / (sock.parent.name + user + ".cnf")
    path.write_text(f"[client]\nuser={user}\npassword={password}\nsocket={sock}\n")
    path.chmod(0o600)
    return ["--defaults-file", path]


def check(*args, fail=False):
    r = sp.run(args, text=True, capture_output=True, timeout=60)
    assert password not in r.stderr + r.stdout
    assert (r.returncode != 0) == fail, (args, r.stdout, r.stderr)
    return r.stderr if fail else r.stdout


def export(name, *flags, user="owner", fail=False):
    return check(dump, work / name, "--database", "shop", *auth(src, user),
                 "--rows-per-file", "500", *flags, fail=fail)


def empty():
    assert sql(dst, "SELECT COUNT(*) FROM information_schema.schemata WHERE "
               "schema_name NOT IN ('mysql','performance_schema','information_schema','sys')") == "0"


def exercise():
    sql(src, """CREATE DATABASE shop; USE shop;
        CREATE TABLE items (id INT PRIMARY KEY, n BIGINT NOT NULL);
        CREATE TABLE other (n INT);
        INSERT INTO items VALUES (1,5)""")
    export("plain")
    check(load, work / "plain", "--execute", *auth(dst))
    assert sql(dst, "SELECT n FROM shop.items") == "5"
    sql(dst, "DROP DATABASE shop")
    sql(src, """USE shop;
        SET NAMES utf8mb4 COLLATE utf8mb4_bin;
        SET sql_mode='STRICT_ALL_TABLES';
        CREATE DEFINER=owner@localhost TRIGGER z BEFORE INSERT ON items FOR EACH ROW SET NEW.n = NEW.n + 1;
        SET sql_mode='';
        CREATE DEFINER=owner@localhost TRIGGER a BEFORE INSERT ON items FOR EACH ROW SET NEW.n=NEW.n*3;
        CREATE DEFINER=owner@localhost TRIGGER u BEFORE UPDATE ON items FOR EACH ROW SET NEW.n=OLD.n+NEW.n;
        INSERT INTO items VALUES(2,5);
        SET cte_max_recursion_depth=11000;
        INSERT INTO other WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM s WHERE n<10000) SELECT * FROM s""")
    export("ordinary", fail=True)
    export("blind", flag, user="limited", fail=True)
    sql(src, "SET GLOBAL partial_revokes=1")
    export("partial", flag, fail=True)
    export("partial_plain", fail=True)
    sql(src, "SET GLOBAL partial_revokes=0")
    export("mixed", "--views", flag, fail=True)
    assert not (work / "mixed").exists()
    sql(src, "CREATE DATABASE away; CREATE TABLE away.t(n INT); CREATE PROCEDURE away.p() SELECT 1")
    for i, body in enumerate(["INSERT INTO away.t VALUES(1)", "CALL away.p()",
                              "SET NEW.n=ABS(NEW.n)", "SET @x=NEW.n"]):
        sql(src, "USE shop; CREATE DEFINER=owner@localhost TRIGGER bad BEFORE INSERT ON items FOR EACH ROW " + body)
        export("unsafe" + str(i), flag, fail=True)
        sql(src, "DROP TRIGGER shop.bad")
    sql(src, "USE shop; CREATE VIEW v AS SELECT n FROM items")
    export("view", flag, fail=True)
    sql(src, "DROP VIEW shop.v")
    export("ok", flag)
    folder = work / "ok"
    args = [load, folder, "--execute", *auth(dst)]
    check(load, folder, "--dry-run", flag)
    check(load, folder, "--execute", *auth(dst, "limited"), flag, fail=True)
    for flags in [[], ["--views"], ["--foreign-keys"], ["--append-native"],
                  ["--batch-native", flag], ["--threads", "2", flag],
                  ["--resume", work / "receipt", flag], ["--views", flag],
                  ["--target-database", "elsewhere", flag]]:
        check(*args, *flags, fail=True)
    if "OLD_LOADER" in os.environ:
        check(os.environ["OLD_LOADER"], *args[1:], fail=True)
    empty()
    data = folder / "triggers.json"
    index = folder / "triggers.manifest"
    original, manifest = data.read_bytes(), index.read_bytes()
    data.unlink()
    check(*args, flag, fail=True)
    index.unlink()
    check(*args, fail=True)
    if "OLD_LOADER" in os.environ:
        check(os.environ["OLD_LOADER"], *args[1:], fail=True)
    index.write_bytes(manifest)
    data.write_bytes(original)
    (folder / "dump.partial").touch()
    check(*args, flag, fail=True)
    (folder / "dump.partial").unlink()
    (folder / "extra.sql").symlink_to(data)
    check(*args, flag, fail=True)
    (folder / "extra.sql").unlink()
    for path in [index, data, *folder.glob("*.00000.trg.native.sql")]:
        buf = path.read_bytes()
        path.write_bytes(buf[:-1])
        check(*args, flag, fail=True)
        path.write_bytes(buf)
    for key, value in [("body", "SET NEW.n=NEW.n; CALL away.p()"),
                       ("body", "SET NEW.n=NEW.missing"), ("order", 3),
                       ("table", "absent"), ("mode", "BAD_MODE"), ("name", "a"),
                       ("client", "latin1"), ("definer", "root@localhost")]:
        obj = json.loads(original)
        obj["entries"][0][key] = value
        forged = json.dumps(obj, separators=(",", ":")).encode()
        data.write_bytes(forged)
        line = lambda b: f"{hashlib.sha256(b).hexdigest()} {len(b)}".encode()
        index.write_bytes(manifest.replace(line(original), line(forged)))
        check(*args, flag, fail=True)
        empty()
    data.write_bytes(original)
    index.write_bytes(manifest)
    sql(dst, "GRANT TRIGGER ON *.* TO limited@localhost")
    check(load, folder, "--execute", *auth(dst, "limited"), flag, fail=True)
    empty()
    sql(dst, "REVOKE UPDATE ON *.* FROM owner@localhost")
    check(*args, flag, fail=True)
    empty()
    sql(dst, "GRANT UPDATE ON *.* TO owner@localhost")
    print("ordinary restore, unsafe definitions, privileges, incompatible modes and corruption passed")
    with sp.Popen([*args, flag]) as proc:
        try:
            for _ in range(300):
                assert proc.poll() is None
                try:
                    count = int(sql(dst, "SELECT COUNT(*) FROM shop.other"))
                except AssertionError:
                    continue
                if count:
                    break
            else:
                raise AssertionError("no rows restored")
        finally:
            proc.kill()
    catalog = """SELECT trigger_name,event_manipulation,event_object_table,action_order,
        action_statement,action_timing,sql_mode,definer,character_set_client,
        collation_connection,database_collation FROM information_schema.triggers
        WHERE trigger_schema='shop' ORDER BY trigger_name"""
    assert not sql(dst, catalog)
    check(*args, flag, fail=True)
    sql(dst, "DROP DATABASE shop")
    before = sql(dst, "SHOW GRANTS FOR owner@localhost")
    assert "verified 3 triggers" in check(*args, flag)
    assert sql(dst, "SHOW GRANTS FOR owner@localhost") == before
    assert sql(src, catalog) == sql(dst, catalog)
    for name in "zau":
        query = "SHOW CREATE TRIGGER shop." + name
        assert sql(src, query).rsplit("\t", 1)[0] == sql(dst, query).rsplit("\t", 1)[0]
    for sock in (src, dst):
        assert sql(sock, "SELECT n FROM shop.items ORDER BY id") == "5\n18"
        assert sql(sock, "SELECT COUNT(*) FROM shop.other") == "10000"
        assert sql(sock, """INSERT INTO shop.items VALUES(3,6);
            UPDATE shop.items SET n=4 WHERE id=2;
            SELECT n FROM shop.items ORDER BY id""") == "5\n22\n21"
    print("interruption, grants, SHOW CREATE, history [5,18] and new writes [5,22,21] passed")


def run(test, *options):
    global work, src, dst
    with tempfile.TemporaryDirectory(dir=os.getenv("OBJECT_TEST_TMP", "/tmp")) as tmp:
        work = Path(tmp)
        os.environ["MYSQL_TEST_LOGIN_FILE"] = str(work / "absent")
        os.environ.pop("MYSQL_PWD", None)
        with server("src", options) as src, server("dst", options) as dst:
            test()


if __name__ == "__main__":
    run(exercise)
