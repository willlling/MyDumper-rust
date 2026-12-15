"""Run after cargo build --locked with MySQL 8 client and server tools on PATH."""

from pathlib import Path
import subprocess as sp
import tempfile

import resume as r
from resume import sql, ENV, command, reject, reseal

# Compare fixed-width wire bytes for every width, including the high bit.
widths = range(1, 65)
bits = ",".join(f"b{i} BIT({i}) DEFAULT b'1'" for i in widths)
columns = ",".join(f"b{i}" for i in widths)
high = ",".join(str(1 << (i-1)) for i in widths)
full = ",".join(str((1 << i)-1) for i in widths)
values = ",".join(f"HEX(CAST(b{i} AS BINARY))" for i in widths)
snapshot = f"""
SHOW CREATE DATABASE demo;
SHOW CREATE TABLE demo.a;
SHOW CREATE TABLE demo.bag;
SELECT id,j IS NULL,HEX(j),JSON_TYPE(j),JSON_TYPE(j->'$[0]'),JSON_TYPE(j->'$[1]'),
       JSON_TYPE(j->'$[2]'),JSON_TYPE(j->'$[3]'),JSON_TYPE(j->'$[4]'),y,{values}
       FROM demo.a ORDER BY id;
SELECT id,HEX(doc),JSON_TYPE(doc),y,HEX(CAST(b AS BINARY)),d FROM demo.bag ORDER BY id;
START TRANSACTION;
INSERT INTO demo.a(id) VALUES (99);
SELECT HEX(j),y,{values} FROM demo.a WHERE id=99;
ROLLBACK;
"""


def fixture(port):
    sql(port, f"""SET NAMES utf8mb4;
    CREATE DATABASE demo;
    CREATE TABLE demo.a (id INT PRIMARY KEY,j JSON DEFAULT (JSON_ARRAY()),y YEAR DEFAULT 0000,
        {bits}) ENGINE=InnoDB;
    INSERT INTO demo.a(id,j,y,{columns}) VALUES
        (1,'[1,1.0,-9223372036854775808,18446744073709551615,1e100,9007199254740993,1.0000000000000002]',1901,{high}),
        (2,'null',2155,{full});
    INSERT INTO demo.a(id,j,y,b1,b64) VALUES (3,NULL,NULL,NULL,NULL),(4,'{{}}',0000,0,0);
    INSERT INTO demo.a(id) VALUES (5);
    CREATE TABLE demo.bag(id INT PRIMARY KEY,doc JSON,y YEAR DEFAULT 2155,
        b BIT(9) DEFAULT b'1',d DATE) ENGINE=InnoDB;
    INSERT INTO demo.bag VALUES
        (1,JSON_OBJECT('雪.🍇',JSON_ARRAY(true,false,NULL,JSON_OBJECT('x',CONCAT('🍇',CHAR(0,10,34,39,92 USING utf8mb4))))),0000,256,'2024-02-29'),
        (2,'[]',DEFAULT,DEFAULT,NULL),(3,NULL,NULL,NULL,NULL),(4,'1.5',1901,0,NULL);
    """)
    for i, expr in enumerate(["JSON_OBJECT('x',JSON_ARRAY(CAST(1.0 AS DECIMAL(2,1))))",
                              "JSON_ARRAY(DATE '2020-01-01')",
                              "JSON_ARRAY(CAST(1 AS UNSIGNED))"]):
        sql(port, f"INSERT INTO demo.a(id,j) VALUES(10,{expr})")
        path = r.work / f"lossy{i}"
        reject(dump(port, path), "JSON value or type cannot round-trip")
        assert (path / "dump.partial").exists() and not (path / "mydumper-rs.manifest").exists()
        sql(port, "DELETE FROM demo.a WHERE id=10")


def dump(port, path, *options):
    return ["target/debug/mydumper-rs", path, "--database", "demo", "--port", str(port),
            "--rows-per-file", "2", *options]


def run(source, target, codec, expected):
    directory = r.work / "dump"
    options = [] if codec == "plain" else ["--compress", codec, "--threads", "2",
                                             "--allow-global-read-lock", "--split-primary-key"]
    sp.run(dump(source, directory, *options), env=ENV, check=True)
    normal = ["target/debug/myloader-rs", directory, "--execute", "--port", str(target),
              "--login-path", "native"]
    batch = normal + ["--batch-native", "--threads", "2"]
    chunk = next(directory.glob("demo.bag.00000.native.sql*"))
    original = chunk.read_bytes()
    chunk.write_bytes(original[:-1])
    reject(normal, "manifest")
    chunk.write_bytes(original)
    if codec == "plain":
        for old, new in [(b"0000,", b"1900,"), (b"X'0100'", b"X'0200'"),
                         (b"X'0100'", b"X'01'"), (b"_utf8mb4 X'", b"_utf8mb4 X'ff"),
                         (b"_utf8mb4 X'", b"X'"), (b"0000,", b"0000+1,")]:
            assert old in original
            with reseal(chunk, original.replace(old, new)):
                reject(batch, "batch preflight")
                reject(command(target, "--resumable"), "native preflight")
                assert not (r.work / "receipt").exists()
    for args in [normal, batch]:
        sp.run(args, env=ENV, check=True)
        assert sql(target, snapshot) == expected
        sql(target, "DROP DATABASE demo")

    # Commit table a and interrupt the next table before its commit.
    r.disconnect(target, "mid", committed=3)
    assert sql(target, "SELECT COUNT(*) FROM demo.bag") == "0"
    mismatch = "target row content mismatch: a"
    for change, undo, error in [
        ("y=1902", "y=1901", mismatch),
        ("b64=1", "b64=9223372036854775808", mismatch),
        ("j=NULL", "j='null'", mismatch),
        ("j=JSON_SET(j,'$[1]',CAST(1.0 AS DECIMAL(2,1)))",
         "j=JSON_SET(j,'$[1]',1e0)", "JSON value or type cannot round-trip: a.j"),
    ]:
        row = 2 if change == "j=NULL" else 1
        # Force a physical update even when MySQL considers 1.0 equal across types.
        if "DECIMAL" in change:
            sql(target, "UPDATE demo.a SET j=JSON_SET(j,'$[1]',2) WHERE id=1")
        sql(target, f"UPDATE demo.a SET {change} WHERE id={row}")
        if "DECIMAL" in change:
            assert sql(target, "SELECT JSON_TYPE(j->'$[1]') FROM demo.a WHERE id=1") == "DECIMAL"
        r.unchanged_on_rejection(target, change, error, "SELECT COUNT(*) FROM demo.bag")
        if "DECIMAL" in change:
            sql(target, "UPDATE demo.a SET j=JSON_SET(j,'$[1]',2) WHERE id=1")
        sql(target, f"UPDATE demo.a SET {undo} WHERE id={row}")
    for _ in range(2):
        sp.run(command(target), env=ENV, check=True)
        assert sql(target, snapshot) == expected
    sql(target, "DROP DATABASE demo; DROP DATABASE _myloader_rs_v1")
    print(codec, "DDL, defaults, JSON types, BIT(1..64), YEAR and resume passed")


with tempfile.TemporaryDirectory() as tmp:
    base = Path(tmp)
    ENV.update(HOME=tmp, MYSQL_TEST_LOGIN_FILE=str(base / ".mylogin.cnf"))
    sp.run(["mysql_config_editor", "set", "--login-path=native", "--user=root", "--password"],
           input=r.PASSWORD + "\n", text=True, env=ENV, start_new_session=True, check=True)
    with r.server(base / "source") as src, r.server(base / "target") as dst:
        print(sql(src, "SELECT VERSION()"), sql(dst, "SELECT VERSION()"))
        r.work = base
        fixture(src)
        expected = sql(src, snapshot)
        print(sql(src, "SELECT j,JSON_TYPE(j->'$[1]'),JSON_TYPE(j->'$[3]') FROM demo.a WHERE id=1"))
        r.account(dst)
        for mode in ("plain", "gzip", "zstd"):
            r.work = base / mode
            r.work.mkdir()
            run(src, dst, mode, expected)
