"""Only disposable pairs. Pass --docker 8.0 or 8.4 on Linux, otherwise use PATH."""
import argparse
import contextlib
from pathlib import Path
import struct
import subprocess as sp
import tempfile
import time

import mysql.connector

import resume as r
from resume import ENV, sql, command, reject


@contextlib.contextmanager
def server(path, version):
    if not version:
        with r.server(path) as port:
            yield port
        return
    container = sp.check_output([
        "docker", "run", "-d", "--rm", "-e", "MYSQL_ROOT_PASSWORD",
        "-e", "MYSQL_ROOT_HOST=%", "-p", "127.0.0.1::3306", "mysql:" + version,
    ], env=dict(ENV, MYSQL_ROOT_PASSWORD=r.PASSWORD), text=True).strip()
    try:
        addr = sp.check_output(["docker", "port", container, "3306/tcp"], text=True)
        host, number = addr.strip().split(":")
        assert host == r.HOST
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


HIGH = 1 << 63
FULL = (1 << 64) - 1
MEMBERS = ",".join(["''", "'茶'", "'1'", "'a b'"] + [f"'v{i}'" for i in range(5, 65)])
DDL = """SHOW CREATE DATABASE demo; SHOW CREATE TABLE demo.a; SHOW CREATE TABLE demo.bag;
SELECT column_name,character_set_name,collation_name FROM information_schema.columns
WHERE table_schema='demo' AND table_name='a' ORDER BY ordinal_position;
SELECT id,HEX(e),HEX(s),HEX(g),HEX(l),HEX(b),y,t,j,dollars,HEX(rawdata) FROM demo.a ORDER BY id;"""


def dump(port, path, *options):
    return ["target/debug/mydumper-rs", path, "--database", "demo", "--port", str(port),
            "--rows-per-file", "2", *options]


def fixture(port):
    sql(port, f"""SET NAMES utf8mb4; CREATE DATABASE demo CHARACTER SET utf8mb4;
    CREATE TABLE demo.a(
        id INT PRIMARY KEY,
        f FLOAT DEFAULT 1.0000001192092896e0, d DOUBLE DEFAULT 1.0000000000000002e0,
        e ENUM('2','1','','a b','it''s','a,b','雪') DEFAULT '1',
        s SET({MEMBERS}) CHARACTER SET utf8mb3 COLLATE utf8mb3_bin DEFAULT 1,
        g ENUM('茶','乗','1') CHARACTER SET gbk COLLATE gbk_bin DEFAULT '乗',
        l SET('é','1','a b') CHARACTER SET latin1 DEFAULT 'é',
        b BIT(9) DEFAULT b'1', y YEAR DEFAULT 0000, t DATETIME(3) DEFAULT '2024-01-01 00:00:00.123',
        j JSON, dollars DECIMAL(10,3) DEFAULT -1.200, rawdata VARBINARY(8) DEFAULT X'00FF'
    ) ENGINE=InnoDB;
    INSERT INTO demo.a(id,f,d,e,s,g,l) VALUES
        (1,1e0,1e0,1,0,2,5),
        (2,3.4028234663852886e38,1.7976931348623157e308,2,{HIGH},1,1),
        (3,-3.4028234663852886e38,-1.7976931348623157e308,3,{FULL},3,3),
        (4,1.401298464324817e-45,5e-324,4,{HIGH+2},2,2),
        (5,-1.1754943508222875e-38,-2.2250738585072014e-308,5,1,1,0),
        (6,0,0,6,2,2,7),(7,NULL,NULL,NULL,NULL,NULL,NULL),
        (8,-1.23456789e25,1.2345678901234567e-250,7,8,3,4);
    INSERT INTO demo.a(id,j) VALUES (9,JSON_ARRAY(1,1e0));
    CREATE TABLE demo.bag LIKE demo.a;
    INSERT INTO demo.bag SELECT * FROM demo.a;
    """)
    for n, definition in enumerate([
        "v FLOAT(10,2)", "v DOUBLE(10,2)", "v ENUM('a') CHARACTER SET sjis",
        "v ENUM('a','')", "v DOUBLE DEFAULT (RAND())", "v ENUM('🍇','a')",
    ]):
        sql(port, f"SET NAMES utf8mb4; CREATE TABLE demo.bad({definition})")
        if n == 3:
            sql(port, "INSERT IGNORE INTO demo.bad VALUES('invalid')")
        path = r.work / f"bad{n}"
        reject(dump(port, path), ["unsupported native", "unsupported native", "unsupported text",
                                  "non-reversible", "unsupported exact", "ambiguous member"][n])
        assert (path / "dump.partial").exists() and not (path / "mydumper-rs.manifest").exists()
        sql(port, "DROP TABLE demo.bad")


def snapshot(port):
    # Independent prepared protocol. No FLOAT text, decimal comparison or tolerance.
    def bits(fmt, x):
        return None if x is None else struct.pack(fmt, x).hex()

    with mysql.connector.connect(host=r.HOST, port=port, user="root", password=r.PASSWORD,
                                 use_pure=True) as db, db.cursor(prepared=True) as c:
        result = []
        for table in ("a", "bag"):
            c.execute(f"INSERT INTO demo.{table}(id) VALUES(99)")
            c.execute(f"""SELECT id,f,d,e+0,CAST(s AS UNSIGNED),g+0,l+0
                          FROM demo.{table} ORDER BY id""")
            rows = [(i, bits(">f", f), bits(">d", d), e, s, g, l)
                    for i, f, d, e, s, g, l in c.fetchall()]
            result.append(rows)
        db.rollback()
    return sql(port, DDL), result


def run(src, dst, codec, expected):
    directory = r.work / "dump"
    options = [] if codec == "plain" else ["--compress", codec, "--threads", "2",
                                            "--allow-global-read-lock", "--split-primary-key"]
    sp.run(dump(src, directory, *options), env=ENV, check=True)
    normal = ["target/debug/myloader-rs", directory, "--execute", "--port", str(dst),
              "--login-path", "exact"]
    batch = normal + ["--batch-native", "--threads", "2"]
    if codec == "plain":
        chunk = directory / "demo.a.00000.native.sql"
        old = b"(1,1e0,1e0,1,0,"
        assert old in chunk.read_bytes()
        for bad in [b"1e-500,1e0,1,0", b"1e0,NaN,1,0", b"1e0,1e0,0,0",
                    b"1e0,1e0,'1',0", b"1e0,1e0,1,18446744073709551616"]:
            with r.reseal(chunk, chunk.read_bytes().replace(old, b"(1," + bad + b",")):
                reject(batch, "batch preflight")
                reject(command(dst, "--resumable"), "native preflight")
    for mode, args in [("normal", normal), ("batch", batch)]:
        sp.run(args, env=ENV, check=True)
        actual = snapshot(dst)
        assert actual == expected, actual
        print(codec, mode, "both tables, all rows and defaults match")
        sql(dst, "DROP DATABASE demo")

    r.disconnect(dst, "mid", committed=len(list(directory.glob("demo.a.*.native.sql*"))))
    assert sql(dst, "SELECT COUNT(*) FROM demo.bag") == "0"
    for col, changed, original in [("f", "1.0000001192092896e0", "1e0"),
                                   ("d", "1.0000000000000002e0", "1e0"),
                                   ("e", 3, 1), ("s", 1, 0), ("s", HIGH, 0)]:
        sql(dst, f"UPDATE demo.a SET {col}={changed} WHERE id=1")
        r.unchanged_on_rejection(dst, col, "target row content mismatch: a",
                                 "SELECT COUNT(*) FROM demo.bag")
        sql(dst, f"UPDATE demo.a SET {col}={original} WHERE id=1")
    for _ in range(2):
        sp.run(command(dst), env=ENV, check=True)
        actual = snapshot(dst)
        assert actual == expected, actual
    print(codec, "resume and repeat match all rows and defaults")
    sql(dst, "DROP DATABASE demo; DROP DATABASE _myloader_rs_v1")


parser = argparse.ArgumentParser()
parser.add_argument("--docker", choices=("8.0", "8.4"))
version = parser.parse_args().docker
with tempfile.TemporaryDirectory() as tmp:
    base = Path(tmp)
    ENV.update(HOME=tmp, MYSQL_TEST_LOGIN_FILE=str(base / ".mylogin.cnf"))
    sp.run(["mysql_config_editor", "set", "--login-path=exact", "--user=root", "--password"],
           input=r.PASSWORD + "\n", text=True, env=ENV, start_new_session=True, check=True)
    with server(base / "src", version) as src, server(base / "dst", version) as dst:
        print(sql(src, "SELECT VERSION()"), sql(dst, "SELECT VERSION()"))
        r.work = base
        fixture(src)
        expected = snapshot(src)
        rows = expected[1][0]
        print("id FLOAT DOUBLE ENUM SET gbk latin1", *rows, sep="\n")
        # CREATE LIKE and INSERT SELECT can themselves lose defaults and
        # empty SET bits. Compare each table with its own stored values.
        print("bag", *expected[1][1], sep="\n")
        assert rows[1][1:5] == ("7f7fffff", "7fefffffffffffff", 2, HIGH)
        assert rows[2][1:5] == ("ff7fffff", "ffefffffffffffff", 3, FULL)
        assert rows[3][1:5] == ("00000001", "0000000000000001", 4, HIGH+2)
        assert rows[-1][1:] == ("3f800001", "3ff0000000000001", 2, 1, 2, 1)
        r.account(dst)
        if version:
            sql(dst, "RENAME USER 'loader'@'localhost' TO 'loader'@'%'")
        for mode in ("plain", "gzip", "zstd"):
            r.work = base / mode
            r.work.mkdir()
            run(src, dst, mode, expected)
